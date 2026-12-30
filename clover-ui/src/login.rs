//! Вход аккаунта: отдельное окно системного браузера со своим профилем
//! (`%LOCALAPPDATA%\clover\browser`) и портом CDP 9333. Фоновый поток раз в
//! ~1.2 с читает cookie страницы входа и, как только появилась сессионная
//! cookie провайдера, отдаёт её движку (`Command::Add`) и ждёт вердикт движка.
//! Главный поток окна при этом не простаивает и не замирает.

use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use clover::api::desktop::{Command, submit};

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
    /// Движок проверяет вход: отмена уже не может отозвать команду.
    Saving(usize),
    /// Аккаунт добавлен движком.
    Added(usize),
    /// Не вышло: движок недоступен, вход отклонён или время вышло.
    Failed(usize),
}

impl Phase {
    #[must_use]
    pub fn busy(self) -> bool {
        matches!(self, Self::Waiting(_) | Self::Saving(_))
    }
    #[must_use]
    pub fn can_cancel(self) -> bool {
        matches!(self, Self::Waiting(_))
    }
}

/// Одно задание входа: что открыть и куда отдать забранную cookie.
#[derive(Clone)]
struct Job {
    leaf: usize,
    provider: &'static str,
    url: &'static str,
    /// Повторный вход в существующий аккаунт: имя, которое он сохраняет.
    label: Option<String>,
    /// claude: идентификатор старого аккаунта, который заменит новый вход.
    replace_id: Option<String>,
    /// Номер задания: новый `begin`/`cancel` меняет его, и старый поток сдаётся.
    serial: u64,
}

static PHASE: Mutex<Phase> = Mutex::new(Phase::Idle);
static JOB: Mutex<Option<Job>> = Mutex::new(None);
/// Живая строка состояния под панелью: «открываю браузер…», «войдите…».
static HINT: Mutex<String> = Mutex::new(String::new());
static RUNNING: AtomicBool = AtomicBool::new(false);
static GEN: AtomicU64 = AtomicU64::new(0);

fn set_phase(phase: Phase) {
    if let Ok(mut g) = PHASE.lock() {
        *g = phase;
    }
}
fn set_hint(text: &str) {
    if let Ok(mut g) = HINT.lock() {
        *g = text.to_string();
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
    phase().busy()
}

/// Строка состояния текущего входа (или чем он кончился, до `take_report`).
#[must_use]
pub fn hint() -> String {
    HINT.lock().map(|g| g.clone()).unwrap_or_default()
}

/// Итог входа: фаза и сообщение. Отдаётся один раз, фаза сбрасывается в `Idle`.
pub fn take_report() -> Option<(Phase, String)> {
    let mut g = PHASE.lock().ok()?;
    let report = *g;
    if !matches!(report, Phase::Added(_) | Phase::Failed(_)) {
        return None;
    }
    *g = Phase::Idle;
    let message = HINT
        .lock()
        .map(|mut h| std::mem::take(&mut *h))
        .unwrap_or_default();
    Some((report, message))
}

/// Начать вход нового аккаунта: окно браузера + ожидание сессионной cookie.
pub fn begin(i: usize, url: &'static str, provider: &'static str) {
    start(Job {
        leaf: i,
        provider,
        url,
        label: None,
        replace_id: None,
        serial: GEN.fetch_add(1, Ordering::SeqCst) + 1,
    });
}

/// Войти заново в существующий аккаунт: та же строка (имя и маршрут) получает
/// свежую cookie. Для claude строку задаёт `replace_id` — у cookie нет имени.
pub fn relogin(
    i: usize,
    url: &'static str,
    provider: &'static str,
    label: Option<String>,
    replace_id: Option<String>,
) {
    start(Job {
        leaf: i,
        provider,
        url,
        label,
        replace_id,
        serial: GEN.fetch_add(1, Ordering::SeqCst) + 1,
    });
}

/// Отменить ожидание входа (кнопка «отмена»).
pub fn cancel() {
    if let Ok(mut g) = JOB.lock()
        && phase().can_cancel()
    {
        *g = None;
        set_hint("");
        set_phase(Phase::Idle);
    }
}

fn current_job() -> Option<Job> {
    JOB.lock().ok().and_then(|g| g.clone())
}

fn start(job: Job) {
    let leaf = job.leaf;
    {
        let Ok(mut g) = JOB.lock() else {
            return;
        };
        if g.is_some() || phase() != Phase::Idle {
            return;
        }
        *g = Some(job);
        set_hint("Открываем браузер…");
        set_phase(Phase::Waiting(leaf));
    }
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(worker);
}

#[allow(clippy::too_many_lines)]
fn worker() {
    loop {
        while let Some(job) = current_job() {
            if !run_job(&job) {
                break;
            }
        }
        RUNNING.store(false, Ordering::SeqCst);
        // A new begin() may have arrived right after the queue emptied and
        // before the flag was cleared; pick it up instead of stranding it.
        if current_job().is_none() || RUNNING.swap(true, Ordering::SeqCst) {
            break;
        }
    }
}

/// Одно задание целиком. `true` — задание кончилось, можно брать следующее.
#[allow(clippy::too_many_lines)]
fn run_job(job: &Job) -> bool {
    let start = Instant::now();
    if let Err(message) = open_login_browser(job) {
        finish(job.serial, Phase::Failed(job.leaf), &message);
        return true;
    }
    if let Ok(g) = JOB.lock()
        && g.as_ref().is_some_and(|cur| cur.serial == job.serial)
    {
        set_hint("Войдите в браузере");
    }
    let mut misses = 0u8;
    while current_job().is_some_and(|cur| cur.serial == job.serial) {
        if grab(job.leaf, job.provider, job).is_some() {
            close_login_browser();
            return true;
        }
        if !cdp_up() {
            misses = misses.saturating_add(1);
            if misses >= 3 {
                finish(
                    job.serial,
                    Phase::Failed(job.leaf),
                    "окно входа закрыто без входа на сайт",
                );
                return true;
            }
        } else {
            misses = 0;
        }
        if start.elapsed() > LIMIT {
            close_login_browser();
            finish(job.serial, Phase::Failed(job.leaf), "время входа вышло");
            return true;
        }
        std::thread::sleep(POLL);
    }
    // The single worker owns this login window until the next job starts.
    close_login_browser();
    true
}

/// Завершить задание: сообщение в подсказку, фаза, снять задание.
fn finish(serial: u64, phase: Phase, message: &str) {
    if let Ok(mut g) = JOB.lock()
        && g.as_ref().is_some_and(|job| job.serial == serial)
    {
        *g = None;
        set_hint(message);
        set_phase(phase);
    }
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

fn profile_dir() -> String {
    let dir = std::env::var("LOCALAPPDATA").unwrap_or_default();
    format!("{dir}\\clover\\browser")
}

/// Открыть чистый вход: закрыть прежнее окно входа, поднять новое и снять с
/// профиля cookie прошлой сессии, чтобы старый вход не был принят за новый.
fn open_login_browser(job: &Job) -> Result<(), String> {
    let Some(exe) = browser_exe() else {
        return Err("не найден Edge или Chrome".to_string());
    };
    if cdp_up() {
        close_login_browser();
        wait_port(false, Duration::from_secs(3));
        if cdp_up() {
            kill_port_owner();
            wait_port(false, Duration::from_secs(3));
        }
        if cdp_up() {
            return Err("прежнее окно входа не закрылось — закройте его вручную".to_string());
        }
    }
    let profile = profile_dir();
    let _ = std::fs::create_dir_all(&profile);
    std::process::Command::new(exe)
        .arg(format!("--remote-debugging-port={CDP_PORT}"))
        .arg(format!("--user-data-dir={profile}"))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("about:blank")
        .spawn()
        .map_err(|error| format!("не удалось открыть браузер: {error}"))?;
    if !wait_port(true, Duration::from_secs(15)) {
        return Err("окно браузера не открылось".to_string());
    }
    let domains = cookie_domains(job.leaf);
    if let Some(path) = cdp_ws_path(domains) {
        let _ = cdp_call(&path, r#"{"id":1,"method":"Network.clearBrowserCookies"}"#);
    }
    // Only now the page is the provider's sign-in form; the stripped profile
    // cannot hand back the session of a previous sign-in.
    if let Some(path) = cdp_ws_path(domains) {
        let request = format!(
            r#"{{"id":1,"method":"Page.navigate","params":{{"url":"{}"}}}}"#,
            job.url
        );
        let _ = cdp_call(&path, &request);
    }
    Ok(())
}

fn wait_port(up: bool, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        if cdp_up() == up {
            return true;
        }
        if start.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

/// Last resort when the login window ignores `Browser.close`: end the process
/// that listens on the CDP port (it is our own isolated window).
fn kill_port_owner() {
    #[cfg(windows)]
    {
        let output = std::process::Command::new("netstat")
            .args(["-ano", "-p", "TCP"])
            .output();
        let Ok(output) = output else { return };
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let (Some(local), Some(pid)) = (fields.nth(1), fields.nth(2)) else {
                continue;
            };
            if local.ends_with(&format!(":{CDP_PORT}")) && line.contains("LISTENING") {
                let _ = std::process::Command::new("taskkill")
                    .args(["/PID", pid, "/F"])
                    .output();
            }
        }
    }
}

fn cdp_up() -> bool {
    TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], CDP_PORT)),
        Duration::from_millis(200),
    )
    .is_ok()
}

/// Тело ответа CDP-HTTP (`/json`, `/json/version`).
fn cdp_http(path: &str) -> Option<String> {
    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, CDP_PORT)).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(900)));
    s.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .ok()?;
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (_, body) = text.split_once("\r\n\r\n")?;
    Some(body.trim().to_string())
}

/// WS-путь вкладки: предпочитаем страницу провайдера, иначе первую.
fn cdp_ws_path(domains: &[&str]) -> Option<String> {
    let body = cdp_http("/json")?;
    let list: serde_json::Value = serde_json::from_str(&body).ok()?;
    let mut fallback = None;
    for tab in list.as_array()? {
        if tab.get("type").and_then(|v| v.as_str()) != Some("page") {
            continue;
        }
        let Some(path) = tab
            .get("webSocketDebuggerUrl")
            .and_then(|v| v.as_str())
            .and_then(|url| {
                url.split("://")
                    .nth(1)?
                    .split_once('/')
                    .map(|(_, p)| format!("/{p}"))
            })
        else {
            continue;
        };
        let page = tab.get("url").and_then(|v| v.as_str()).unwrap_or("");
        if domains.iter().any(|d| page.contains(d)) {
            return Some(path);
        }
        fallback.get_or_insert(path);
    }
    fallback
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
    let path = cdp_ws_path(&["claude.ai", "chatgpt.com", "google.com", "grok.com"])?;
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

/// Закрыть окно входа после того, как cookie забрана (профиль остаётся чистым).
fn close_login_browser() {
    if let Some(path) = cdp_browser_ws() {
        let _ = cdp_call(&path, r#"{"id":1,"method":"Browser.close"}"#);
    }
}

fn cdp_browser_ws() -> Option<String> {
    let body = cdp_http("/json/version")?;
    let version: serde_json::Value = serde_json::from_str(&body).ok()?;
    let url = version.get("webSocketDebuggerUrl")?.as_str()?;
    let path = url.split("://").nth(1)?.split_once('/')?.1;
    Some(format!("/{path}"))
}

/// Забрать cookie и отдать движку. `Some` — задание закончено (успех или отказ
/// движка), `None` — ждём дальше.
fn grab(i: usize, provider: &str, job: &Job) -> Option<()> {
    let cookies = browser_cookies()?;
    let cookie = pick_cookie_header(i, &cookies)?;
    // Serialize the last cancellable moment with cancel/start. Never submit
    // a stale login if the user closed it while the browser was responding.
    {
        let current = JOB.lock().ok()?;
        if current.as_ref()?.serial != job.serial || !phase().can_cancel() {
            return None;
        }
        set_phase(Phase::Saving(i));
    }
    let (reply, result) = std::sync::mpsc::channel();
    if !submit(Command::Add {
        provider: provider.to_string(),
        cookie,
        label: job.label.clone(),
        replace_id: job.replace_id.clone(),
        reply,
    }) {
        finish(job.serial, Phase::Failed(i), "движок не принял команду");
        return Some(());
    }
    set_hint("проверяю вход на сайте…");
    let (outcome, message) = await_add(i, &result);
    finish(job.serial, outcome, &message);
    Some(())
}

// This is the dedicated login worker, not the UI or the engine dispatcher.
// A slow probe is not a rejection: hold Saving until this particular command
// replies or its sender disappears. No local timer can make it safe to retry.
fn await_add(i: usize, rx: &std::sync::mpsc::Receiver<Result<String, String>>) -> (Phase, String) {
    match rx.recv() {
        Ok(Ok(message)) => (Phase::Added(i), message),
        Ok(Err(message)) => (Phase::Failed(i), message),
        Err(_) => (Phase::Failed(i), "Проверьте список аккаунтов".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_only_finishes_on_its_own_reply_or_disconnect() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (other, unrelated) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || await_add(1, &rx));
        other.send(Err("rejected".to_string())).unwrap();
        assert!(await_add(2, &unrelated) == (Phase::Failed(2), "rejected".into()));
        assert!(!worker.is_finished());
        tx.send(Ok("saved".to_string())).unwrap();
        assert!(worker.join().unwrap() == (Phase::Added(1), "saved".into()));
        drop(other);
        assert!(await_add(2, &unrelated).0 == Phase::Failed(2));
    }

    #[test]
    fn cancellation_cannot_consume_or_replace_a_submitted_login() {
        assert!(Phase::Waiting(1).can_cancel());
        assert!(!Phase::Saving(1).can_cancel());
        assert!(!Phase::Added(1).can_cancel());
        assert!(Phase::Saving(1).busy());
        assert!(Phase::Waiting(2).busy());
        assert!(!Phase::Idle.busy());
    }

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
