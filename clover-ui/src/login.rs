//! Вход нового аккаунта: отдельное окно системного браузера со своим профилем
//! (`%LOCALAPPDATA%\clover\browser`) и портом CDP 9333. Фоновый поток раз в
//! ~1.2 с читает cookie страницы входа и, как только появилась сессионная
//! cookie провайдера, отдаёт её движку (`Command::Add`). Главный поток окна
//! при этом не простаивает и не замирает.

use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use clover::api::desktop::Command;

/// Порт CDP изолированного профиля входа.
const CDP_PORT: u16 = 9333;
/// Сколько ждём вход, прежде чем сдаться.
const LIMIT: Duration = Duration::from_secs(300);
/// Как часто проверяем cookie в открытом браузере.
const POLL: Duration = Duration::from_millis(1200);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Никто не входит.
    Idle,
    /// Ждём вход в браузере для лепестка `i`.
    Waiting(usize),
    /// Аккаунт добавлен движком.
    Added(usize),
    /// Не вышло: движок недоступен или время вышло.
    Failed(usize),
}

/// Что делает один заход к окну браузера.
enum Grab {
    /// Ещё нет сессионной cookie (или браузер закрыт) — ждём дальше.
    Wait,
    /// Cookie забрана и передана движку.
    Added,
    /// Движок не принял команду (сервер не отвечает).
    Refused,
}

static PHASE: Mutex<Phase> = Mutex::new(Phase::Idle);
/// (лепесток, провайдер, адрес входа) текущего ожидания.
static JOB: Mutex<Option<(usize, &'static str, &'static str)>> = Mutex::new(None);
static RUNNING: AtomicBool = AtomicBool::new(false);

fn set_phase(phase: Phase) {
    if let Ok(mut g) = PHASE.lock() {
        *g = phase;
    }
}

/// Текущая фаза входа — окно читает её каждый кадр.
#[must_use]
pub fn phase() -> Phase {
    PHASE.lock().map(|g| *g).unwrap_or(Phase::Idle)
}

/// Ждём ли мы сейчас вход.
#[must_use]
pub fn pending() -> bool {
    matches!(phase(), Phase::Waiting(_))
}

/// Итог входа: отдаётся один раз, фаза сбрасывается в `Idle`.
pub fn take_report() -> Option<Phase> {
    let mut g = PHASE.lock().ok()?;
    match *g {
        Phase::Added(_) | Phase::Failed(_) => {
            let report = *g;
            *g = Phase::Idle;
            Some(report)
        }
        _ => None,
    }
}

/// Начать (или перенацелить) вход: открыть страницу входа провайдера в
/// отдельном окне браузера и ждать сессионную cookie в фоне.
pub fn begin(i: usize, url: &'static str, provider: &'static str) {
    if let Ok(mut g) = JOB.lock() {
        *g = Some((i, provider, url));
    }
    set_phase(Phase::Waiting(i));
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let start = Instant::now();
        let mut opened: Option<usize> = None;
        while let Some((i, provider, url)) = JOB.lock().ok().and_then(|g| *g) {
            if opened != Some(i) {
                if !open_login_browser(url) {
                    set_phase(Phase::Failed(i));
                    if let Ok(mut g) = JOB.lock() {
                        *g = None;
                    }
                    break;
                }
                opened = Some(i);
            }
            match grab(i, provider) {
                Grab::Added => {
                    set_phase(Phase::Added(i));
                    if let Ok(mut g) = JOB.lock() {
                        *g = None;
                    }
                    break;
                }
                Grab::Refused => {
                    set_phase(Phase::Failed(i));
                    if let Ok(mut g) = JOB.lock() {
                        *g = None;
                    }
                    break;
                }
                Grab::Wait => {}
            }
            if start.elapsed() > LIMIT {
                set_phase(Phase::Failed(i));
                if let Ok(mut g) = JOB.lock() {
                    *g = None;
                }
                break;
            }
            std::thread::sleep(POLL);
        }
        RUNNING.store(false, Ordering::SeqCst);
    });
}

/// Домены, с которых берутся cookie провайдера.
fn cookie_domains(i: usize) -> &'static [&'static str] {
    match i {
        0 => &["claude.ai"],
        1 => &["chatgpt.com", "openai.com"],
        2 => &["google.com"],
        _ => &["grok.com", "x.ai"],
    }
}

/// Ключевая cookie сессии провайдера — без неё вход не состоялся.
fn session_cookie_present(i: usize, name: &str) -> bool {
    match i {
        0 => name == "sessionKey",
        1 => name.contains("next-auth.session-token"),
        2 => name == "SID" || name == "__Secure-1PSID",
        _ => name == "sso",
    }
}

/// Собрать `Cookie:` из cookie браузера для провайдера `i`; `None`, пока нет
/// сессионной cookie (значит, вход на сайте ещё не случился).
fn pick_cookie_header(i: usize, cookies: &[(String, String, String)]) -> Option<String> {
    let domains = cookie_domains(i);
    let mut parts = Vec::new();
    let mut has_session = false;
    for (domain, name, value) in cookies {
        if value.is_empty() || !domains.iter().any(|d| domain.ends_with(d)) {
            continue;
        }
        if session_cookie_present(i, name) {
            has_session = true;
        }
        parts.push(format!("{name}={value}"));
    }
    has_session.then(|| parts.join("; "))
}

fn browser_exe() -> Option<&'static str> {
    [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
    ]
    .into_iter()
    .find(|path| std::path::Path::new(path).exists())
}

/// Открыть системный браузер на странице входа: отдельный профиль и порт CDP,
/// чтобы можно было прочитать cookie и не трогать личный профиль владельца.
fn open_login_browser(url: &str) -> bool {
    let Some(exe) = browser_exe() else {
        return false;
    };
    let dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let profile = format!("{dir}\\clover\\browser");
    let _ = std::fs::create_dir_all(&profile);
    std::process::Command::new(exe)
        .arg(format!("--remote-debugging-port={CDP_PORT}"))
        .arg(format!("--user-data-dir={profile}"))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg(url)
        .spawn()
        .is_ok()
}

fn cdp_up() -> bool {
    TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], CDP_PORT)),
        Duration::from_millis(200),
    )
    .is_ok()
}

fn cdp_ws_path() -> Option<String> {
    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, CDP_PORT)).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(900)));
    s.write_all(b"GET /json HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (_, body) = text.split_once("\r\n\r\n")?;
    let list: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
    for tab in list.as_array()? {
        if tab.get("type").and_then(|v| v.as_str()) == Some("page")
            && let Some(url) = tab.get("webSocketDebuggerUrl").and_then(|v| v.as_str())
        {
            let path = url.split("://").nth(1)?.split_once('/')?.1;
            return Some(format!("/{path}"));
        }
    }
    None
}

/// Один CDP-запрос поверх WebSocket; ждём ответ с `id=1`.
fn cdp_call(path: &str, request: &str) -> Option<serde_json::Value> {
    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, CDP_PORT)).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(1500)));
    let handshake = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{CDP_PORT}\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    s.write_all(handshake.as_bytes()).ok()?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if s.read(&mut byte).ok()? == 0 {
            return None;
        }
        head.push(byte[0]);
    }
    if !String::from_utf8_lossy(&head).starts_with("HTTP/1.1 101") {
        return None;
    }
    let payload = request.as_bytes();
    let mask = [0x37u8, 0xfa, 0x21, 0x3d];
    let mut frame = vec![0x81u8];
    if payload.len() < 126 {
        frame.push(0x80 | payload.len() as u8);
    } else if payload.len() < 65_536 {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    s.write_all(&frame).ok()?;
    for _ in 0..40 {
        let mut hdr = [0u8; 2];
        s.read_exact(&mut hdr).ok()?;
        let mut len = u64::from(hdr[1] & 0x7f);
        if len == 126 {
            let mut l = [0u8; 2];
            s.read_exact(&mut l).ok()?;
            len = u64::from(u16::from_be_bytes(l));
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
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body)
            && value.get("id").and_then(|x| x.as_u64()) == Some(1)
        {
            return Some(value);
        }
    }
    None
}

fn browser_cookies() -> Option<Vec<(String, String, String)>> {
    let path = cdp_ws_path()?;
    let reply = cdp_call(&path, r#"{"id":1,"method":"Network.getAllCookies"}"#)?;
    let arr = reply.get("result")?.get("cookies")?.as_array()?;
    let mut out = Vec::new();
    for c in arr {
        let domain = c
            .get("domain")?
            .as_str()?
            .trim_start_matches('.')
            .to_string();
        let name = c.get("name")?.as_str()?.to_string();
        let value = c.get("value")?.as_str()?.to_string();
        out.push((domain, name, value));
    }
    Some(out)
}

fn grab(i: usize, provider: &str) -> Grab {
    if !cdp_up() {
        return Grab::Wait;
    }
    let Some(cookies) = browser_cookies() else {
        return Grab::Wait;
    };
    let Some(cookie) = pick_cookie_header(i, &cookies) else {
        return Grab::Wait;
    };
    if clover::api::desktop::submit(Command::Add {
        provider: provider.to_string(),
        cookie,
    }) {
        Grab::Added
    } else {
        Grab::Refused
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie(domain: &str, name: &str) -> (String, String, String) {
        (domain.to_string(), name.to_string(), "v".to_string())
    }

    #[test]
    fn claude_needs_session_key_and_drops_other_domains() {
        let mut all = vec![
            cookie("example.test", "sessionKey"),
            cookie("claude.ai", "lang"),
        ];
        assert!(pick_cookie_header(0, &all).is_none());
        all.push(cookie("claude.ai", "sessionKey"));
        let header = pick_cookie_header(0, &all).expect("header");
        assert!(header.contains("sessionKey=v"));
        assert!(header.contains("lang=v"));
        assert!(!header.contains("example.test"));
    }

    #[test]
    fn chatgpt_accepts_both_session_token_names() {
        let all = vec![
            cookie("chatgpt.com", "__Secure-next-auth.session-token"),
            cookie("openai.com", "oai-did"),
        ];
        let header = pick_cookie_header(1, &all).expect("header");
        assert!(header.contains("__Secure-next-auth.session-token=v"));
        assert!(header.contains("oai-did=v"));
    }

    #[test]
    fn gemini_needs_a_google_session() {
        let all = vec![cookie("google.com", "SAPISID"), cookie("google.com", "NID")];
        assert!(pick_cookie_header(2, &all).is_none());
        let mut all = all;
        all.push(cookie("google.com", "__Secure-1PSID"));
        assert!(pick_cookie_header(2, &all).is_some());
    }

    #[test]
    fn grok_needs_sso() {
        let all = vec![cookie("grok.com", "x-userid")];
        assert!(pick_cookie_header(3, &all).is_none());
        let mut all = all;
        all.push(cookie("grok.com", "sso"));
        assert!(pick_cookie_header(3, &all).is_some());
    }
}
