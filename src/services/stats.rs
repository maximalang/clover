//! Request telemetry for the clover window.
//!
//! One slot per leaf, all counters lock-free on the hot path. The window polls
//! `GET /api/state` and reads the snapshot: latency (EWMA of the time it took the
//! engine to answer with upstream headers), throughput (estimated output tokens
//! per second from the bytes that left the engine), requests per second over the
//! last minute, share of traffic, and a nine-bucket pulse of recent latencies.
//!
//! Estimates are labelled as such in the API: tokens come from body bytes, not
//! from the upstream's usage block, because the body streams straight through
//! the engine and nothing in it is parsed on the way out.

use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use axum::response::Response;
use futures::StreamExt;

const NAMES: [&str; 4] = ["claude", "grok", "gemini", "chatgpt"];
const WINDOW_SECS: u64 = 60;

struct Slot {
    requests: AtomicU64,
    errors: AtomicU64,
    latency_x10: AtomicU64,
    tok_x10: AtomicU64,
    recent: Mutex<VecDeque<Instant>>,
    hist: Mutex<[u8; 9]>,
}

static CLAUDE: Slot = Slot::new();
static GROK: Slot = Slot::new();
static GEMINI: Slot = Slot::new();
static CHATGPT: Slot = Slot::new();

impl Slot {
    const fn new() -> Self {
        Self {
            requests: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            latency_x10: AtomicU64::new(0),
            tok_x10: AtomicU64::new(0),
            recent: Mutex::new(VecDeque::new()),
            hist: Mutex::new([2; 9]),
        }
    }
}

fn slot(name: &str) -> Option<&'static Slot> {
    match name {
        "claude" => Some(&CLAUDE),
        "grok" => Some(&GROK),
        "gemini" => Some(&GEMINI),
        "chatgpt" => Some(&CHATGPT),
        _ => None,
    }
}

/// Exponential moving average in fixed point; `alpha` is 1/alpha of the old value kept.
fn ewma(target: &AtomicU64, sample: u64, keep: u64) {
    let _ = target.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
        if old == 0 {
            Some(sample.max(1))
        } else {
            Some((old * (keep - 1) / keep) + (sample.max(1) / keep))
        }
    });
}

fn latching_flags(hist: &mut [u8; 9], bucket: u8) {
    hist.rotate_left(1);
    hist[8] = bucket.clamp(2, 9);
}

/// Records a finished (headers came back) request for `leaf`.
///
/// `latency` is how long the engine waited before it could answer — the number a
/// person reads as "отклик".
pub fn record(leaf: &'static str, latency_ms: u64, ok: bool) {
    let Some(s) = slot(leaf) else { return };
    s.requests.fetch_add(1, Ordering::Relaxed);
    if !ok {
        s.errors.fetch_add(1, Ordering::Relaxed);
    }
    ewma(&s.latency_x10, latency_ms.saturating_mul(10).max(10), 5);
    if let Ok(mut q) = s.recent.lock() {
        let now = Instant::now();
        q.push_back(now);
        while let Some(front) = q.front() {
            if now.duration_since(*front).as_secs() > WINDOW_SECS {
                q.pop_front();
            } else {
                break;
            }
        }
    }
    if let Ok(mut h) = s.hist.lock() {
        latching_flags(&mut h, u8::try_from(latency_ms / 100).unwrap_or(u8::MAX));
    }
}

fn note_output(leaf: &'static str, bytes: u64, millis: u128) {
    let Some(s) = slot(leaf) else { return };
    if bytes == 0 || millis < 50 {
        return;
    }
    // ~4 bytes per output token; SSE framing makes this an estimate, not a bill.
    let x10 = u128::from(bytes) * 2500 / millis;
    ewma(&s.tok_x10, u64::try_from(x10).unwrap_or(u64::MAX), 4);
}

/// Wraps a leaf response so its body is measured on the way out.
///
/// Latency is taken here, before the body starts flowing; throughput is taken
/// when the stream ends. A non-success answer is counted and passed through
/// with any active site deadline reflected in `Retry-After`.
#[must_use]
pub fn track(leaf: &'static str, started: Instant, response: Response) -> Response {
    let status = response.status();
    record(
        leaf,
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        status.is_success(),
    );
    if !status.is_success() {
        let mut response = response;
        if matches!(status.as_u16(), 429 | 503)
            && let Some(wait) = crate::providers::shared::availability::wait_for(leaf)
            && crate::providers::shared::availability::retry_after(response.headers())
                .is_none_or(|old| wait > old)
        {
            response
                .headers_mut()
                .insert(http::header::RETRY_AFTER, wait.as_secs().into());
        }
        return response;
    }
    let (parts, body) = response.into_parts();
    let stream = body.into_data_stream();
    let mut pinned = Box::pin(stream);
    let counted = async_stream::stream! {
        let t0 = Instant::now();
        let mut bytes: u64 = 0;
        while let Some(chunk) = pinned.next().await {
            match chunk {
                Ok(data) => {
                    bytes += data.len() as u64;
                    yield Ok::<_, axum::Error>(data);
                }
                Err(error) => yield Err(error),
            }
        }
        note_output(leaf, bytes, t0.elapsed().as_millis());
    };
    Response::from_parts(parts, axum::body::Body::from_stream(counted))
}

/// Per-leaf numbers for `GET /api/state`.
#[must_use]
pub fn snapshot() -> serde_json::Value {
    let mut counts: [u64; 4] = [0; 4];
    for (i, name) in NAMES.iter().enumerate() {
        if let Some(s) = slot(name)
            && let Ok(q) = s.recent.lock()
        {
            let now = Instant::now();
            counts[i] = q
                .iter()
                .filter(|t| now.duration_since(**t).as_secs() <= WINDOW_SECS)
                .count() as u64;
        }
    }
    let total: u64 = counts.iter().sum();
    let mut out = serde_json::Map::new();
    for (i, name) in NAMES.iter().enumerate() {
        let Some(s) = slot(name) else { continue };
        let hist: [u8; 9] = s.hist.lock().map_or([0; 9], |h| *h);
        let share = (counts[i] * 100).checked_div(total).unwrap_or_default();
        let rate = counts[i]
            .saturating_mul(100)
            .saturating_add(WINDOW_SECS / 2)
            / WINDOW_SECS;
        out.insert(
            (*name).to_string(),
            serde_json::json!({
                "latency_ms": (s.latency_x10.load(Ordering::Relaxed) / 10),
                "tok_s": (s.tok_x10.load(Ordering::Relaxed) / 10),
                "rps_x100": rate,
                "rps": f64::from(u32::try_from(rate).unwrap_or(u32::MAX))/100.0,
                "share": share,
                "hist": hist,
                "requests": s.requests.load(Ordering::Relaxed),
                "errors": s.errors.load(Ordering::Relaxed),
                "window_s": WINDOW_SECS,
            }),
        );
    }
    serde_json::Value::Object(out)
}
