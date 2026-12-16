//! clover-ui — окно движка clover на чистом Win32 GDI.
//!
//! Визуал тот же, что был в egui-версии: четыре ASCII-лепестка с контуром,
//! карточка-панель внутри каждого (9 строк), виды «аккаунты» и «впн · прокси»,
//! `[ set... ]` в правом нижнем углу. Рендер без GPU: двойная буферизация,
//! текст через `TextOutW`, анимация — таймер 90 мс. В простое окно не
//! перерисовывается.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod data;

use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows::core::{PCWSTR, w};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DeleteDC, DeleteObject,
    EndPaint, FF_MODERN, FIXED_PITCH, FW_NORMAL, FillRect, GetClientRect, GetDC,
    GetTextExtentPoint32W, HBITMAP, HDC, HFONT, InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
    Polygon, ReleaseDC, SRCCOPY, SelectObject, SetBkMode, SetTextColor, TRANSPARENT, TextOutW,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_V};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetMessageW, GetSystemMetrics, GetWindowRect, HTCAPTION, HTCLIENT, IDC_ARROW, LoadCursorW, MSG,
    PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_SHOW, SetTimer,
    TranslateMessage, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_MOUSEMOVE, WM_NCHITTEST, WM_PAINT, WM_TIMER, WNDCLASSEXW, WS_EX_APPWINDOW, WS_POPUP,
    WS_SYSMENU, WS_VISIBLE,
};

// ── палитра ────────────────────────────────────────────────────────────────
const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((b as u32) << 16 | (g as u32) << 8 | r as u32)
}
const BG: COLORREF = rgb(10, 13, 18);
const STRIP: COLORREF = rgb(15, 18, 24);
const DIM: COLORREF = rgb(0x4e, 0x58, 0x68);
const DIM2: COLORREF = rgb(0x8a, 0x95, 0xa8);
const FAINT: COLORREF = rgb(0x39, 0x42, 0x4f);
const GREEN: COLORREF = rgb(0x3d, 0xdc, 0x88);
const AMBER: COLORREF = rgb(0xe0, 0xb2, 0x5f);
const RED: COLORREF = rgb(0xe0, 0x79, 0x5f);
const INK: COLORREF = rgb(0xe6, 0xec, 0xf6);
const PANEL: COLORREF = rgb(14, 17, 23);

const CARD_FONT: f32 = 13.0;
const CARD_LH: f32 = 18.0;
const CARD_CH: f32 = 26.0;
const CARD_ROWS: usize = 9;
const MARGIN: f32 = 16.0;
const DELTAS: [(f32, f32); 4] = [(-59.7, 16.3), (7.3, 62.9), (46.8, -25.3), (3.9, -56.1)];

fn provider_of(petal: &str) -> &'static str {
    match petal {
        "gpt" => "chatgpt",
        "claude" => "claude",
        "gemini" => "gemini",
        _ => "grok",
    }
}

fn cell() -> f32 {
    data::STAGE / data::COLS as f32
}
fn lh_grid() -> f32 {
    data::STAGE / data::ROWS as f32
}

fn stage_bbox() -> (f32, f32, f32, f32) {
    let (c, l) = (cell(), lh_grid());
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for (i, p) in data::PETALS.iter().enumerate() {
        for &(col, row) in p.path {
            let x = col as f32 * c + DELTAS[i].0;
            let y = row as f32 * l + DELTAS[i].1;
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x + c);
            y1 = y1.max(y + l);
        }
    }
    (x0, y0, x1, y1)
}

#[derive(Clone, Copy)]
struct Xf {
    bx: f32,
    by: f32,
}

impl Xf {
    fn p(&self, i: usize, x: f32, y: f32) -> (f32, f32) {
        (MARGIN + x + DELTAS[i].0 - self.bx, MARGIN + y + DELTAS[i].1 - self.by)
    }
}

fn petal_poly(meta: &data::Petal, expand: f32) -> Vec<(f32, f32)> {
    let (c, l) = (cell(), lh_grid());
    let n = meta.path.len();
    let base: Vec<(f32, f32)> = meta
        .path
        .iter()
        .map(|&(col, row)| ((col as f32 + 0.5) * c, (row as f32 + 0.5) * l))
        .collect();
    let (mut mx, mut my) = (0.0f32, 0.0f32);
    for p in &base {
        mx += p.0;
        my += p.1;
    }
    mx /= n as f32;
    my /= n as f32;
    (0..n)
        .map(|i| {
            let p = base[i];
            let a = base[(i + n - 1) % n];
            let b = base[(i + 1) % n];
            let (tx, ty) = (b.0 - a.0, b.1 - a.1);
            let len = (tx * tx + ty * ty).sqrt().max(1e-3);
            let (mut nx, mut ny) = (ty / len, -tx / len);
            if nx * (p.0 - mx) + ny * (p.1 - my) < 0.0 {
                nx = -nx;
                ny = -ny;
            }
            (p.0 + nx * expand, p.1 + ny * expand)
        })
        .collect()
}

fn blend(a: COLORREF, b: COLORREF, t: f32) -> COLORREF {
    let t = t.clamp(0.0, 1.0);
    let ch = |shift: u32| {
        let av = ((a.0 >> shift) & 0xFF) as f32;
        let bv = ((b.0 >> shift) & 0xFF) as f32;
        ((av + (bv - av) * t) as u32) & 0xFF
    };
    COLORREF(ch(0) | (ch(8) << 8) | (ch(16) << 16))
}

fn petal_color(i: usize) -> COLORREF {
    let c = data::PETALS[i].color;
    rgb(c[0], c[1], c[2])
}

fn spaced(s: &str) -> String {
    s.chars().map(|c| c.to_string()).collect::<Vec<_>>().join(" ")
}

// ── конфиг и HTTP ──────────────────────────────────────────────────────────

fn find_config() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CLOVER_CONFIG") {
        let p = PathBuf::from(p);
        if p.exists() {
            return Some(p);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [
        dir.join("clover.toml"),
        dir.join("..").join("clover.toml"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("clover-live").join("clover.toml"),
    ]
    .into_iter()
    .find(|p| p.exists())
}

fn parse_config(cfg: &str) -> (u16, String) {
    let mut port = 8484u16;
    let mut admin = String::new();
    let mut in_section = false;
    for line in cfg.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_section = true;
            continue;
        }
        if in_section {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "port" => {
                    if let Ok(p) = v.trim().parse() {
                        port = p;
                    }
                }
                "admin_password" => admin = v.trim().trim_matches('"').to_string(),
                _ => {}
            }
        }
    }
    (port, admin)
}

fn http(port: u16, method: &str, path: &str, token: &str, body: Option<&str>) -> Result<(u16, String), String> {
    let mut sock = TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("clover не отвечает: {e}"))?;
    let _ = sock.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = sock.set_write_timeout(Some(Duration::from_secs(5)));
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    if !token.is_empty() {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(b) = body {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    sock.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    if let Some(b) = body {
        sock.write_all(b.as_bytes()).map_err(|e| e.to_string())?;
    }
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, rest) = match text.split_once("\r\n\r\n") {
        Some((h, b)) => (h, b),
        None => (text.as_str(), ""),
    };
    let code: u16 = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    Ok((code, rest.to_string()))
}

fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn shorten(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn error_text(body: &str) -> String {
    match serde_json::from_str::<Value>(body) {
        Ok(v) => v
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| v.get("message").and_then(Value::as_str))
            .map(str::to_string)
            .unwrap_or_else(|| shorten(body, 90)),
        Err(_) => shorten(body, 90),
    }
}

// ── буфер обмена ───────────────────────────────────────────────────────────

unsafe fn clipboard_set(hwnd: HWND, s: &str) -> bool {
    let wide: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) else {
            let _ = CloseClipboard();
            return false;
        };
        let ptr = GlobalLock(mem) as *mut u16;
        if ptr.is_null() {
            let _ = CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(mem);
        let ok = SetClipboardData(13, Some(windows::Win32::Foundation::HANDLE(mem.0))).is_ok();
        let _ = CloseClipboard();
        ok
    }
}

unsafe fn clipboard_get(hwnd: HWND) -> Option<String> {
    unsafe {
        OpenClipboard(Some(hwnd)).ok()?;
        let handle = GetClipboardData(13).ok()?;
        let hg = windows::Win32::Foundation::HGLOBAL(handle.0);
        let ptr = GlobalLock(hg) as *const u16;
        if ptr.is_null() {
            let _ = CloseClipboard();
            return None;
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 && len < 200_000 {
            len += 1;
        }
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
        let _ = GlobalUnlock(hg);
        let _ = CloseClipboard();
        Some(out)
    }
}

// ── состояние ──────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum View {
    Main,
    Acc,
    Net,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditKind {
    New,
    Proxy,
}

#[derive(Clone)]
struct Edit {
    i: usize,
    kind: EditKind,
    buf: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Act {
    Toggle(usize),
    Ping(usize),
    View(usize, View),
    AccSel(usize, usize),
    AccDel(usize),
    EditStart(usize, EditKind),
    EditOk,
    EditCancel,
    OpenCfg,
    CopyAddr,
    CopyKey,
    Refresh,
    CfgClose,
}

#[derive(Clone)]
struct AccRow {
    id: String,
    label: String,
    status: String,
    egress: Option<String>,
}

struct Site {
    view: View,
    acc: usize,
    ms: Option<u32>,
}

struct Buffer {
    dc: HDC,
    bmp: HBITMAP,
    w: i32,
    h: i32,
}

struct Fonts {
    name: HFONT,
    hdr: HFONT,
    big: HFONT,
    sm: HFONT,
    lbl: HFONT,
    cont: HFONT,
}

struct App {
    sites: [Site; 4],
    accs: [Vec<AccRow>; 4],
    kill: Vec<String>,
    password: String,
    cfg_json: Option<String>,
    port: u16,
    admin: String,
    online: bool,
    err: String,
    toast: String,
    toast_at: Option<Instant>,
    edit: Option<Edit>,
    cfg_open: bool,
    hot: Option<Act>,
    hits: Vec<(RECT, Act)>,
    hwnd: HWND,
    fonts: Fonts,
    buf: Option<Buffer>,
    xf: Xf,
    started: Instant,
    last_refresh: Instant,
    w: i32,
    h: i32,
}

thread_local! {
    static APP: RefCell<Option<Box<App>>> = const { RefCell::new(None) };
}

impl App {
    fn new(hwnd: HWND, xf: Xf, w: i32, h: i32) -> Box<Self> {
        let (port, admin) = find_config()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|c| parse_config(&c))
            .unwrap_or((8484, String::new()));
        unsafe {
            let screen = GetDC(None);
            let mk = |size: f32| -> HFONT {
                let wide: Vec<u16> = "Consolas".encode_utf16().chain(std::iter::once(0)).collect();
                CreateFontW(
                    -(size * 1.1).round() as i32,
                    0,
                    0,
                    0,
                    FW_NORMAL.0,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    u32::from(FIXED_PITCH.0) | u32::from(FF_MODERN.0),
                    PCWSTR(wide.as_ptr()),
                )
            };
            let fonts = Fonts {
                name: mk(14.0),
                hdr: mk(11.0),
                big: mk(15.5),
                sm: mk(10.5),
                lbl: mk(13.0),
                cont: mk(13.0),
            };
            ReleaseDC(None, screen);
            let now = Instant::now();
            Box::new(Self {
                sites: [
                    Site { view: View::Main, acc: 0, ms: None },
                    Site { view: View::Main, acc: 0, ms: None },
                    Site { view: View::Main, acc: 0, ms: None },
                    Site { view: View::Main, acc: 0, ms: None },
                ],
                accs: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
                kill: Vec::new(),
                password: String::new(),
                cfg_json: None,
                port,
                admin,
                online: false,
                err: String::new(),
                toast: String::new(),
                toast_at: None,
                edit: None,
                cfg_open: false,
                hot: None,
                hits: Vec::new(),
                hwnd,
                fonts,
                buf: None,
                xf,
                started: now,
                last_refresh: now - Duration::from_secs(10),
                w,
                h,
            })
        }
    }

    fn invalidate(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn say(&mut self, text: impl Into<String>) {
        self.toast = text.into();
        self.toast_at = Some(Instant::now());
    }

    fn api(&mut self, method: &str, path: &str, body: Option<&str>) -> Result<(u16, String), String> {
        http(self.port, method, path, &self.admin, body)
    }

    fn is_on(&self, i: usize) -> bool {
        let name = provider_of(data::PETALS[i].name);
        !self.kill.iter().any(|k| k == name || (name == "chatgpt" && k == "gpt"))
    }

    fn any_on(&self) -> bool {
        (0..4).any(|i| self.is_on(i))
    }

    fn refresh(&mut self) {
        self.last_refresh = Instant::now();
        match self.api("GET", "/api/config", None) {
            Ok((200, body)) => {
                if let Ok(v) = serde_json::from_str::<Value>(&body) {
                    self.kill = v["kill_switch"]
                        .as_array()
                        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                        .unwrap_or_default();
                    if let Some(p) = v["password"].as_str() {
                        self.password = p.to_string();
                    }
                    self.cfg_json = Some(body);
                }
                self.online = true;
            }
            Ok((code, body)) => {
                self.online = false;
                self.err = format!("GET /api/config → {code}: {}", error_text(&body));
            }
            Err(e) => {
                self.online = false;
                self.err = e;
            }
        }
        if !self.online {
            return;
        }
        match self.api("GET", "/api/accounts", None) {
            Ok((200, body)) => {
                if let Ok(v) = serde_json::from_str::<Value>(&body) {
                    for i in 0..4 {
                        let provider = provider_of(data::PETALS[i].name);
                        let mut rows = Vec::new();
                        if let Some(arr) = v[provider].as_array() {
                            for item in arr {
                                rows.push(AccRow {
                                    id: item["id"].as_str().unwrap_or("").to_string(),
                                    label: item["label"].as_str().unwrap_or("").to_string(),
                                    status: item["status"].as_str().unwrap_or("").to_string(),
                                    egress: item["egress"].as_str().map(str::to_string),
                                });
                            }
                        }
                        self.accs[i] = rows;
                        let len = self.accs[i].len();
                        if len == 0 {
                            self.sites[i].acc = 0;
                        } else if self.sites[i].acc >= len {
                            self.sites[i].acc = len - 1;
                        }
                    }
                }
                self.err.clear();
            }
            Ok((code, body)) => self.err = format!("GET /api/accounts → {code}: {}", error_text(&body)),
            Err(e) => self.err = e,
        }
    }

    fn ping_provider(&mut self, i: usize) {
        let t0 = Instant::now();
        match http(self.port, "GET", "/healthz", "", None) {
            Ok((200, _)) => {
                self.sites[i].ms = Some(t0.elapsed().as_millis().max(1) as u32);
                self.say("clover отвечает");
            }
            Ok((code, _)) => self.err = format!("/healthz → {code}"),
            Err(e) => self.err = e,
        }
    }

    fn toggle_kill(&mut self, i: usize) {
        let Some(cfg) = self.cfg_json.clone() else {
            self.err = "конфиг ещё не получен".to_string();
            return;
        };
        let Ok(mut v) = serde_json::from_str::<Value>(&cfg) else { return };
        let name = provider_of(data::PETALS[i].name);
        let mut list: Vec<String> = v["kill_switch"]
            .as_array()
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let on = list.iter().any(|k| k == name || (name == "chatgpt" && k == "gpt"));
        if on {
            list.retain(|k| !(k == name || (name == "chatgpt" && k == "gpt")));
        } else {
            list.push(name.to_string());
        }
        v["kill_switch"] = json!(list);
        match self.api("POST", "/api/config", Some(&v.to_string())) {
            Ok((200, _)) => {
                self.say(if on { format!("kill-switch снят: {name}") } else { format!("kill-switch включён: {name}") });
                self.refresh();
            }
            Ok((code, body)) => self.err = format!("POST /api/config → {code}: {}", error_text(&body)),
            Err(e) => self.err = e,
        }
    }

    fn delete_selected(&mut self, i: usize) {
        let k = self.sites[i].acc;
        let Some(a) = self.accs[i].get(k).cloned() else { return };
        let provider = provider_of(data::PETALS[i].name);
        match self.api("DELETE", &format!("/api/accounts/{provider}/{}/", enc(&a.id)), None) {
            Ok((200 | 204, _)) => {
                self.say(format!("удалён: {}", a.label));
                self.refresh();
            }
            Ok((code, body)) => self.err = format!("DELETE → {code}: {}", error_text(&body)),
            Err(e) => self.err = e,
        }
    }

    fn commit_edit(&mut self) {
        let Some(edit) = self.edit.take() else { return };
        let text = edit.buf.trim().to_string();
        let i = edit.i;
        match edit.kind {
            EditKind::New => {
                let provider = provider_of(data::PETALS[i].name);
                let parts: Vec<&str> = text.split('|').map(str::trim).collect();
                if parts.len() < 2 || parts[1].is_empty() {
                    self.err = "формат: метка | cookie | прокси".to_string();
                    self.edit = Some(Edit { i, kind: edit.kind, buf: text });
                    return;
                }
                let label = parts[0];
                let cookie = parts[1];
                let egress = parts.get(2).map(|s| s.to_string()).filter(|s| !s.is_empty());
                let mut body = json!({ "provider": provider, "cookie": cookie });
                if !label.is_empty() {
                    body["label"] = json!(label);
                }
                if let Some(e) = egress {
                    body["egress"] = json!(e);
                }
                match self.api("POST", "/api/accounts", Some(&body.to_string())) {
                    Ok((200 | 201, _)) => {
                        self.say(format!("аккаунт добавлен: {} ({provider})", if label.is_empty() { "—" } else { label }));
                        self.err.clear();
                        self.refresh();
                    }
                    Ok((code, body)) => self.err = format!("POST /api/accounts → {code}: {}", error_text(&body)),
                    Err(e) => self.err = e,
                }
            }
            EditKind::Proxy => {
                let k = self.sites[i].acc;
                let Some(a) = self.accs[i].get(k).cloned() else { return };
                let provider = provider_of(data::PETALS[i].name);
                let egress = if text.is_empty() { Value::Null } else { json!(text) };
                let body = json!({ "egress": egress }).to_string();
                match self.api("PATCH", &format!("/api/accounts/{provider}/{}/", enc(&a.id)), Some(&body)) {
                    Ok((200, _)) => {
                        self.say(format!("egress обновлён: {}", a.label));
                        self.err.clear();
                        self.refresh();
                    }
                    Ok((code, body)) => self.err = format!("PATCH → {code}: {}", error_text(&body)),
                    Err(e) => self.err = e,
                }
            }
        }
    }

    fn act(&mut self, hit: Act) {
        match hit {
            Act::Toggle(i) => self.toggle_kill(i),
            Act::Ping(i) => self.ping_provider(i),
            Act::View(i, v) => self.sites[i].view = v,
            Act::AccSel(i, k) => self.sites[i].acc = k,
            Act::AccDel(i) => self.delete_selected(i),
            Act::EditStart(i, kind) => {
                let buf = if kind == EditKind::Proxy {
                    self.accs[i].get(self.sites[i].acc).and_then(|a| a.egress.clone()).unwrap_or_default()
                } else {
                    String::new()
                };
                self.edit = Some(Edit { i, kind, buf });
            }
            Act::EditOk => self.commit_edit(),
            Act::EditCancel => self.edit = None,
            Act::OpenCfg => self.cfg_open = true,
            Act::CfgClose => self.cfg_open = false,
            Act::CopyAddr => {
                let addr = format!("http://127.0.0.1:{}/v1", self.port);
                if unsafe { clipboard_set(self.hwnd, &addr) } {
                    self.say("адрес скопирован");
                } else {
                    self.err = "буфер обмена занят".to_string();
                }
            }
            Act::CopyKey => {
                if self.password.is_empty() {
                    self.err = "ключ ещё не получен".to_string();
                } else if unsafe { clipboard_set(self.hwnd, &self.password) } {
                    self.say("ключ скопирован");
                } else {
                    self.err = "буфер обмена занят".to_string();
                }
            }
            Act::Refresh => self.refresh(),
        }
        self.invalidate();
    }

    // ── GDI ────────────────────────────────────────────────────────────────

    unsafe fn fill(&self, dc: HDC, r: RECT, col: COLORREF) {
        unsafe {
            let b = CreateSolidBrush(col);
            FillRect(dc, &r, b);
            let _ = DeleteObject(b.into());
        }
    }

    unsafe fn measure(&self, dc: HDC, s: &str, f: HFONT) -> i32 {
        unsafe {
            SelectObject(dc, f.into());
            let wide: Vec<u16> = s.encode_utf16().collect();
            let mut sz = SIZE::default();
            let _ = GetTextExtentPoint32W(dc, &wide, &mut sz);
            sz.cx
        }
    }

    unsafe fn txt(&self, dc: HDC, x: i32, y: i32, s: &str, col: COLORREF, f: HFONT) -> i32 {
        if s.is_empty() {
            return 0;
        }
        unsafe {
            let wide: Vec<u16> = s.encode_utf16().collect();
            SelectObject(dc, f.into());
            SetTextColor(dc, col);
            SetBkMode(dc, TRANSPARENT);
            let _ = TextOutW(dc, x, y, &wide);
            self.measure(dc, s, f)
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn btn(&mut self, dc: HDC, x: i32, row_y: i32, lh: i32, label: &str, col: COLORREF, align: i8, act: Act) {
        unsafe {
            let (pre, post) = ("[ ", " ]");
            let wpre = self.measure(dc, pre, self.fonts.lbl);
            let wl = self.measure(dc, label, self.fonts.lbl);
            let wpost = self.measure(dc, post, self.fonts.lbl);
            let wt = wpre + wl + wpost;
            let x0 = match align {
                0 => x,
                1 => x - wt / 2,
                _ => x - wt,
            };
            let yy = row_y + 1;
            self.txt(dc, x0, yy, pre, FAINT, self.fonts.lbl);
            self.txt(dc, x0 + wpre, yy, label, col, self.fonts.lbl);
            self.txt(dc, x0 + wpre + wl, yy, post, FAINT, self.fonts.lbl);
            self.hits.push((RECT { left: x0 - 2, top: row_y, right: x0 + wt + 2, bottom: row_y + lh }, act));
        }
    }

    unsafe fn leader(&self, dc: HDC, x0: i32, x1: i32, y: i32) {
        unsafe {
            if x1 <= x0 {
                return;
            }
            let dw = self.measure(dc, "·", self.fonts.lbl).max(1);
            let n = ((x1 - x0) / dw).max(0) as usize;
            if n > 0 {
                self.txt(dc, x0, y, &"·".repeat(n), FAINT, self.fonts.lbl);
            }
        }
    }

    // ── кадр ───────────────────────────────────────────────────────────────

    unsafe fn paint(&mut self, hwnd: HWND) {
        unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let (w, h) = (rc.right, rc.bottom);
            if self.buf.as_ref().map(|b| (b.w, b.h)) != Some((w, h)) {
                if let Some(old) = self.buf.take() {
                    let _ = DeleteObject(old.bmp.into());
                    let _ = DeleteDC(old.dc);
                }
                let dc = CreateCompatibleDC(Some(hdc));
                let bmp = CreateCompatibleBitmap(hdc, w, h);
                SelectObject(dc, bmp.into());
                self.buf = Some(Buffer { dc, bmp, w, h });
            }
            let dc = self.buf.as_ref().expect("buffer").dc;
            self.draw(dc, w, h);
            let _ = BitBlt(hdc, 0, 0, w, h, Some(dc), 0, 0, SRCCOPY);
            let _ = EndPaint(hwnd, &ps);
        }
    }

    unsafe fn draw(&mut self, dc: HDC, w: i32, h: i32) {
        unsafe {
            self.hits.clear();
            self.fill(dc, RECT { left: 0, top: 0, right: w, bottom: h }, BG);
            let t = self.started.elapsed().as_secs_f64();
            let (cc, lg) = (cell(), lh_grid());
            for i in 0..4 {
                let on = self.is_on(i);
                let col = petal_color(i);
                // заливка полигона
                let poly = petal_poly(&data::PETALS[i], 5.0);
                let pts: Vec<POINT> = poly
                    .iter()
                    .map(|&(x, y)| {
                        let (px, py) = self.xf.p(i, x, y);
                        POINT { x: px.round() as i32, y: py.round() as i32 }
                    })
                    .collect();
                let fill_col = blend(BG, col, if on { 0.07 } else { 0.02 });
                let brush = CreateSolidBrush(fill_col);
                let _ = Polygon(dc, &pts, brush);
                let _ = DeleteObject(brush.into());

                let base = if on { 0.86 } else { 0.30 };
                let breath = if on { (0.5 - 0.5 * (std::f64::consts::TAU * (t / 5.5 + i as f64 * 0.21)).cos()) as f32 } else { 0.0 };
                let text_col = blend(BG, col, base + 0.10 * breath);
                let rows: Vec<&str> = data::PETALS[i].rows.split('\n').collect();
                for (r, line) in rows.iter().enumerate() {
                    for (k, ch) in line.chars().enumerate() {
                        if ch == ' ' {
                            continue;
                        }
                        let (px, py) = self.xf.p(i, k as f32 * cc, r as f32 * lg);
                        self.txt(dc, px as i32, py as i32, &ch.to_string(), text_col, self.fonts.cont);
                    }
                }
                if on {
                    let n = data::PETALS[i].path.len() as f64;
                    let pos = (t * 0.10 * n) % n;
                    for (j, &(c2, r2)) in data::PETALS[i].path.iter().enumerate() {
                        let d = ((j as f64 - pos + n / 2.0) % n - n / 2.0).abs();
                        let hh = (-(d * d) / (2.0 * (n * 0.09).powi(2))).exp() as f32;
                        if hh < 0.08 {
                            continue;
                        }
                        let ch = rows.get(r2 as usize).and_then(|l| l.chars().nth(c2 as usize)).unwrap_or(' ');
                        if ch == ' ' {
                            continue;
                        }
                        let (px, py) = self.xf.p(i, c2 as f32 * cc, r2 as f32 * lg);
                        let bright = blend(text_col, rgb(255, 255, 255), 0.55 * hh);
                        self.txt(dc, px as i32, py as i32, &ch.to_string(), bright, self.fonts.cont);
                    }
                }
                self.draw_card(dc, i);
            }

            // сообщение внизу слева
            if !self.err.is_empty() {
                self.txt(dc, 16, h - 26, &shorten(&self.err, 120), RED, self.fonts.hdr);
            } else if let Some(at) = self.toast_at {
                if at.elapsed() < Duration::from_secs(5) {
                    self.txt(dc, 16, h - 26, &self.toast, GREEN, self.fonts.hdr);
                }
            }
            // [ set... ] в правом нижнем углу
            self.btn(dc, w - 16, h - 30, 20, "set...", DIM2, 2, Act::OpenCfg);
            if self.cfg_open {
                self.draw_cfg(dc, w, h);
            }
            // горячая рамка
            if let Some(hv) = self.hot {
                if let Some((r, _)) = self.hits.iter().rev().find(|(_, a)| *a == hv) {
                    let _ = r;
                }
            }
        }
    }

    unsafe fn draw_card(&mut self, dc: HDC, i: usize) {
        unsafe {
            let meta = &data::PETALS[i];
            let lh = CARD_LH as i32;
            let cw = CARD_FONT;
            let wcard = (CARD_CH * cw).round() as i32;
            let (ox, oy) = self.xf.p(
                i,
                meta.cx / 100.0 * data::STAGE - CARD_CH * cw / 2.0,
                meta.cy / 100.0 * data::STAGE - CARD_ROWS as f32 * CARD_LH / 2.0,
            );
            let left = ox.round() as i32;
            let top = oy.round() as i32;
            let mid = left + wcard / 2;
            let right = left + wcard;
            let y = |r: usize| top + r as i32 * lh;
            let on = self.is_on(i);
            let acc_col = if on { petal_color(i) } else { blend(BG, petal_color(i), 0.35) };
            let fade = |c: COLORREF| if on { c } else { blend(BG, c, 0.38) };
            let (ink, dim, dim2, faint) = (fade(INK), fade(DIM), fade(DIM2), fade(FAINT));
            let view = self.sites[i].view;
            let lh_f = lh;

            let strip = |s: &Self, r: usize, x0: i32, x1: i32| {
                s.fill(dc, RECT { left: x0 - 2, top: y(r) - 1, right: x1 + 2, bottom: y(r) + lh - 2 }, STRIP);
            };

            // r0
            strip(self, 0, left, right);
            self.txt(dc, left, y(0) - 1, &spaced(meta.name), acc_col, self.fonts.name);
            let (hdr, hcol) = match view {
                View::Main => (if on { "● в сети" } else { "○ выкл" }, if on { GREEN } else { DIM }),
                View::Acc => ("аккаунты", dim2),
                View::Net => ("впн · прокси", dim2),
            };
            let hw = self.measure(dc, hdr, self.fonts.hdr);
            self.txt(dc, right - hw, y(0) + 2, hdr, hcol, self.fonts.hdr);

            match view {
                View::Main => {
                    let cur = self.accs[i].get(self.sites[i].acc).cloned();
                    let an = cur.as_ref().map(|a| shorten(&a.label, 10)).unwrap_or_else(|| "—".to_string());
                    let vpn_t = cur
                        .as_ref()
                        .and_then(|a| a.egress.as_deref())
                        .map(|e| {
                            let host = e.split("://").nth(1).unwrap_or(e);
                            host.rsplit('@').next().unwrap_or(host).to_string()
                        })
                        .map(|e| shorten(&e, 11))
                        .unwrap_or_else(|| "—".to_string());
                    let t1 = format!("акк {an}");
                    let t2 = format!(" · впн {vpn_t}");
                    let w1 = self.measure(dc, &t1, self.fonts.hdr);
                    let w2 = self.measure(dc, &t2, self.fonts.hdr);
                    let x0 = mid - (w1 + w2) / 2;
                    self.txt(dc, x0, y(1), &t1, dim2, self.fonts.hdr);
                    let has_vpn = cur.as_ref().is_some_and(|a| a.egress.is_some());
                    self.txt(dc, x0 + w1, y(1), &t2, if has_vpn { ink } else { dim }, self.fonts.hdr);

                    // метрики: r2..r5
                    let metric = |s: &mut Self, r: usize, label: &str, val: &str, unit: &str, col: COLORREF| {
                        s.fill(dc, RECT { left: left - 2, top: y(r) - 1, right: right + 2, bottom: y(r) + lh - 2 }, STRIP);
                        s.txt(dc, left, y(r) + 1, label, dim, s.fonts.lbl);
                        let wl = s.measure(dc, label, s.fonts.lbl);
                        let wu = s.measure(dc, unit, s.fonts.sm);
                        let wv = s.measure(dc, val, s.fonts.big);
                        let vx = right - wu;
                        s.txt(dc, vx - wv, y(r) - 2, val, col, s.fonts.big);
                        if !unit.is_empty() {
                            s.txt(dc, right - wu, y(r) + 4, unit, dim2, s.fonts.sm);
                        }
                        s.leader(dc, left + wl + 6, vx - wv - 6, y(r) + 1);
                    };
                    let total: usize = (0..4).map(|k| self.accs[k].len()).sum();
                    let mine = self.accs[i].len();
                    let with_vpn = self.accs[i].iter().filter(|a| a.egress.is_some()).count();
                    let ms_txt = self.sites[i].ms.map(|m| m.to_string()).unwrap_or_else(|| "—".to_string());
                    let ms_col = match self.sites[i].ms {
                        None => dim2,
                        Some(m) if m < 420 => GREEN,
                        Some(m) if m < 480 => AMBER,
                        Some(_) => RED,
                    };
                    metric(self, 2, "отклик", &ms_txt, "мс", ms_col);
                    metric(self, 3, "аккаунтов", &mine.to_string(), "", ink);
                    metric(self, 4, "впн", &with_vpn.to_string(), "", ink);
                    let share = if total == 0 { 0 } else { (mine * 100 / total) as i32 };
                    metric(self, 5, "доля", &format!("{share}%"), "", ink);

                    // r6: точки — по одной на аккаунт
                    let dots: String = (0..mine.min(13)).map(|_| '●').collect();
                    let dw = self.measure(dc, &dots, self.fonts.big);
                    if !dots.is_empty() {
                        self.txt(dc, mid - dw / 2, y(6) + 1, &dots, acc_col, self.fonts.big);
                    }
                    // r7
                    let lbl = if on { "вкл" } else { "выкл" };
                    self.btn(dc, left, y(7), lh_f, lbl, if on { GREEN } else { dim2 }, 0, Act::Toggle(i));
                    self.btn(dc, right, y(7), lh_f, "пинг", if on { dim2 } else { dim }, 2, Act::Ping(i));
                    // r8
                    self.btn(dc, left, y(8), lh_f, "аккаунт", dim2, 0, Act::View(i, View::Acc));
                    self.btn(dc, right, y(8), lh_f, "впн", if with_vpn > 0 { GREEN } else { dim2 }, 2, Act::View(i, View::Net));
                }
                View::Acc => {
                    let editing = self.edit.as_ref().filter(|e| e.i == i).cloned();
                    let list_len = self.accs[i].len();
                    let start = if self.sites[i].acc >= 3 { self.sites[i].acc - 2 } else { 0 };
                    for k in 0..3 {
                        let idx = start + k;
                        if idx >= list_len {
                            break;
                        }
                        let row = 2 + k;
                        strip(self, row, left, right);
                        let sel = idx == self.sites[i].acc;
                        let (rk, rc) = if sel { ("●", acc_col) } else { ("○", dim2) };
                        self.txt(dc, left, y(row) + 1, rk, rc, self.fonts.lbl);
                        let nm = shorten(&self.accs[i][idx].label, 16);
                        self.txt(dc, left + 13, y(row) + 1, &nm, if sel { ink } else { dim2 }, self.fonts.lbl);
                        let st = shorten(&self.accs[i][idx].status, 14);
                        let sw = self.measure(dc, &st, self.fonts.sm);
                        self.txt(dc, right - sw, y(row) + 3, &st, if sel { dim2 } else { faint }, self.fonts.sm);
                        self.hits.push((RECT { left: left - 2, top: y(row), right: right + 2, bottom: y(row) + lh }, Act::AccSel(i, idx)));
                    }
                    if let Some(a) = self.accs[i].get(self.sites[i].acc).cloned() {
                        let eg = a.egress.clone().unwrap_or_else(|| "—".to_string());
                        // r5: egress
                        strip(self, 5, left, right);
                        self.txt(dc, left, y(5) + 1, "egress", dim, self.fonts.lbl);
                        let st = shorten(&eg, 20);
                        let sw = self.measure(dc, &st, self.fonts.sm);
                        self.txt(dc, right - sw, y(5) + 3, &st, if a.egress.is_some() { ink } else { dim2 }, self.fonts.sm);
                        self.leader(dc, left + 52, right - sw - 6, y(5) + 1);

                        strip(self, 6, left, right);
                        self.txt(dc, left, y(6) + 1, "статус", dim, self.fonts.lbl);
                        let st = shorten(&a.status, 20);
                        let sw = self.measure(dc, &st, self.fonts.sm);
                        self.txt(dc, right - sw, y(6) + 3, &st, ink, self.fonts.sm);
                        self.leader(dc, left + 52, right - sw - 6, y(6) + 1);
                    }
                    if let Some(e) = editing {
                        strip(self, 7, left, right);
                        let txt = match e.kind {
                            EditKind::New => format!("{}_", shorten(&e.buf, 40)),
                            EditKind::Proxy => format!("{}_", shorten(&e.buf, 40)),
                        };
                        let lbl = match e.kind {
                            EditKind::New => "акк:",
                            EditKind::Proxy => "прокси:",
                        };
                        self.txt(dc, left, y(7) + 1, lbl, AMBER, self.fonts.lbl);
                        let lw = self.measure(dc, lbl, self.fonts.lbl);
                        self.txt(dc, left + lw + 4, y(7) + 1, &txt, ink, self.fonts.lbl);
                        self.btn(dc, left, y(8), lh_f, "ок", GREEN, 0, Act::EditOk);
                        self.btn(dc, right, y(8), lh_f, "отмена", dim2, 2, Act::EditCancel);
                    } else {
                        self.btn(dc, left, y(7), lh_f, "+ акк", dim2, 0, Act::EditStart(i, EditKind::New));
                        self.btn(dc, mid, y(7), lh_f, "прокси", dim2, 1, Act::EditStart(i, EditKind::Proxy));
                        self.btn(dc, right, y(7), lh_f, "×", RED, 2, Act::AccDel(i));
                        self.btn(dc, left, y(8), lh_f, "обновить", dim2, 0, Act::Refresh);
                        self.btn(dc, right, y(8), lh_f, "назад", dim2, 2, Act::View(i, View::Main));
                    }
                }
                View::Net => {
                    strip(self, 2, left, right);
                    self.txt(dc, left, y(2) + 1, "kill-switch", dim, self.fonts.lbl);
                    self.btn(dc, right, y(2), lh_f, if on { "выкл" } else { "вкл" }, if on { GREEN } else { dim2 }, 2, Act::Toggle(i));

                    let with_vpn = self.accs[i].iter().filter(|a| a.egress.is_some()).count();
                    let total = self.accs[i].len();
                    strip(self, 3, left, right);
                    self.txt(dc, left, y(3) + 1, "прокси", dim, self.fonts.lbl);
                    let v = format!("{with_vpn} из {total}");
                    let vw = self.measure(dc, &v, self.fonts.sm);
                    self.txt(dc, right - vw, y(3) + 3, &v, ink, self.fonts.sm);
                    self.leader(dc, left + 52, right - vw - 6, y(3) + 1);

                    if let Some(a) = self.accs[i].get(self.sites[i].acc).cloned() {
                        strip(self, 5, left, right);
                        self.txt(dc, left, y(5) + 1, "выбран", dim, self.fonts.lbl);
                        let nm = shorten(&a.label, 16);
                        let nw = self.measure(dc, &nm, self.fonts.sm);
                        self.txt(dc, right - nw, y(5) + 3, &nm, ink, self.fonts.sm);
                        self.leader(dc, left + 52, right - nw - 6, y(5) + 1);

                        strip(self, 6, left, right);
                        let eg = shorten(a.egress.as_deref().unwrap_or("—"), 22);
                        self.txt(dc, left, y(6) + 1, &eg, if a.egress.is_some() { acc_col } else { dim2 }, self.fonts.lbl);
                    }
                    self.btn(dc, left, y(8), lh_f, "прокси", dim2, 0, Act::EditStart(i, EditKind::Proxy));
                    self.btn(dc, right, y(8), lh_f, "назад", dim2, 2, Act::View(i, View::Main));
                }
            }
        }
    }

    unsafe fn draw_cfg(&mut self, dc: HDC, w: i32, h: i32) {
        unsafe {
            let bw = 520;
            let bh = 210;
            let x0 = (w - bw) / 2;
            let y0 = (h - bh) / 2;
            let panel = RECT { left: x0, top: y0, right: x0 + bw, bottom: y0 + bh };
            self.fill(dc, panel, PANEL);
            self.fill(dc, RECT { left: x0, top: y0, right: x0 + bw, bottom: y0 + 1 }, AMBER);
            self.fill(dc, RECT { left: x0, top: y0 + bh - 1, right: x0 + bw, bottom: y0 + bh }, FAINT);
            self.fill(dc, RECT { left: x0, top: y0, right: x0 + 1, bottom: y0 + bh }, FAINT);
            self.fill(dc, RECT { left: x0 + bw - 1, top: y0, right: x0 + bw, bottom: y0 + bh }, FAINT);

            self.txt(dc, x0 + 16, y0 + 10, "CLOVER · НАСТРОЙКИ", AMBER, self.fonts.name);

            let addr = format!("http://127.0.0.1:{}/v1", self.port);
            self.txt(dc, x0 + 16, y0 + 44, "адрес", DIM, self.fonts.lbl);
            self.txt(dc, x0 + 110, y0 + 44, &addr, INK, self.fonts.lbl);
            self.btn(dc, x0 + bw - 16, y0 + 40, 20, "копировать", GREEN, 2, Act::CopyAddr);

            self.txt(dc, x0 + 16, y0 + 78, "ключ", DIM, self.fonts.lbl);
            let masked = "•".repeat(self.password.chars().count().clamp(8, 28));
            self.txt(dc, x0 + 110, y0 + 78, &masked, DIM2, self.fonts.lbl);
            self.btn(dc, x0 + bw - 16, y0 + 74, 20, "копировать", GREEN, 2, Act::CopyKey);

            self.txt(dc, x0 + 16, y0 + 112, "kill-switch", DIM, self.fonts.lbl);
            let ks = if self.kill.is_empty() { "—".to_string() } else { self.kill.join(", ") };
            self.txt(dc, x0 + 110, y0 + 112, &shorten(&ks, 40), INK, self.fonts.lbl);

            let status = if self.online {
                format!("clover на 127.0.0.1:{} · онлайн", self.port)
            } else {
                "clover не отвечает".to_string()
            };
            self.txt(dc, x0 + 16, y0 + 146, &status, if self.online { GREEN } else { RED }, self.fonts.sm);

            self.btn(dc, x0 + bw - 16, y0 + bh - 36, 22, "закрыть", DIM2, 2, Act::CfgClose);
        }
    }

    // ── ввод ───────────────────────────────────────────────────────────────

    fn hit_at(&self, x: i32, y: i32) -> Option<Act> {
        self.hits
            .iter()
            .rev()
            .find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
            .map(|(_, a)| *a)
    }

    fn mouse_move(&mut self, x: i32, y: i32) {
        let hit = self.hit_at(x, y);
        if hit != self.hot {
            self.hot = hit;
        }
    }

    fn click(&mut self, x: i32, y: i32) {
        if let Some(hit) = self.hit_at(x, y) {
            self.act(hit);
        }
    }

    fn char_in(&mut self, ch: u32) {
        match ch {
            0x0D => self.commit_edit(),
            0x1B => self.edit = None,
            0x08 => {
                if let Some(e) = self.edit.as_mut() {
                    e.buf.pop();
                }
            }
            c if c >= 0x20 => {
                if let (Some(e), Some(c)) = (self.edit.as_mut(), char::from_u32(c)) {
                    e.buf.push(c);
                }
            }
            _ => {}
        }
        self.invalidate();
    }

    fn paste(&mut self) {
        if let Some(e) = self.edit.as_mut() {
            if let Some(text) = unsafe { clipboard_get(self.hwnd) } {
                e.buf.push_str(&text.replace(['\r', '\n'], " "));
            }
            self.invalidate();
        }
    }
}

// ── окно ───────────────────────────────────────────────────────────────────

fn with_app<R>(f: impl FnOnce(&mut App) -> R, default: R) -> R {
    APP.with(|cell| match cell.borrow_mut().as_mut() {
        Some(a) => f(a),
        None => default,
    })
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            unsafe {
                let mut wr = RECT::default();
                let _ = GetWindowRect(hwnd, &mut wr);
                let cx = x - wr.left;
                let cy = y - wr.top;
                let on_button = with_app(|a| a.hit_at(cx, cy).is_some(), false);
                if on_button {
                    return LRESULT(HTCLIENT as isize);
                }
            }
            LRESULT(HTCAPTION as isize)
        }
        WM_PAINT => {
            with_app(|ui| unsafe { ui.paint(hwnd) }, ());
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_TIMER => {
            with_app(|a| {
                let now = Instant::now();
                if now.duration_since(a.last_refresh) > Duration::from_secs(3) {
                    a.refresh();
                }
                if a.any_on() || now.duration_since(a.last_refresh) < Duration::from_millis(120) {
                    a.invalidate();
                }
            }, ());
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            with_app(|a| a.mouse_move(x, y), ());
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            with_app(|a| a.click(x, y), ());
            LRESULT(0)
        }
        WM_CHAR => {
            with_app(|a| {
                if a.edit.is_some() {
                    a.char_in(wparam.0 as u32);
                }
            }, ());
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 == VK_V.0 as usize {
                let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000 } != 0;
                if ctrl {
                    with_app(|a| a.paste(), ());
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn main() {
    unsafe {
        let (bx0, by0, bx1, by1) = stage_bbox();
        let xf = Xf { bx: bx0, by: by0 };
        let ww = (bx1 - bx0 + 2.0 * MARGIN).ceil() as i32;
        let wh = (by1 - by0 + 2.0 * MARGIN).ceil() as i32;
        let x = (GetSystemMetrics(SM_CXSCREEN) - ww) / 2;
        let y = (GetSystemMetrics(SM_CYSCREEN) - wh) / 2;

        let hinstance = GetModuleHandleW(None).expect("module");
        let class = w!("clover_ui_gdi");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: CreateSolidBrush(BG),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            class,
            w!("clover"),
            WS_POPUP | WS_VISIBLE | WS_SYSMENU,
            x,
            y,
            ww,
            wh,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
        .expect("window");
        let _ = ShowWindow(hwnd, SW_SHOW);
        let mut app = App::new(hwnd, xf, ww, wh);
        app.refresh();
        APP.with(|cell| *cell.borrow_mut() = Some(app));
        SetTimer(Some(hwnd), 1, 90, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
