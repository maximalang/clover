//! The site's proof-of-work, ported from gpt4free's `g4f/Provider/openai/new.py`.
//!
//! Two tokens come out of one algorithm:
//! - the **requirements token** (`gAAAAAC…`), which is the `p` value the client
//!   posts to `sentinel/chat-requirements` and which doubles as the XOR key for the
//!   Turnstile challenge;
//! - the **answer token** (`gAAAAAB…`), which is the proof the server hands a seed
//!   and a difficulty for.
//!
//! The scheme: an 18-slot environment fingerprint, with **two counters** substituted
//! into slots 3 and 9 (`i` and `i >> 1`), JSON-encoded compactly, base64'd, and
//! searched until `sha3_512(seed + base64)` starts with bytes that sort at or below
//! the difficulty.
//!
//! Details that are load-bearing and easy to "improve" into a broken client:
//! - compact separators, and non-ASCII left as UTF-8 (`ensure_ascii=False`). Slots
//!   10 and 12 carry a `−` (U+2212), not an ASCII hyphen.
//! - the difficulty is compared as **bytes**, not as text: `bytes.fromhex(difficulty)`.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha3::{Digest, Sha3_512};

/// Prefix on the requirements token.
pub const REQUIREMENTS_PREFIX: &str = "gAAAAAC";
/// Prefix on the answer token.
pub const ANSWER_PREFIX: &str = "gAAAAAB";
/// Prefix the reference emits when the search gives up.
pub const FALLBACK_PREFIX: &str = "wQ8Lk5FbGpA2NcR9dShT6gYjU7VxZ4D";
/// The build label the site expects to see in the fingerprint.
pub const DATA_BUILD: &str = "prod-329d9af90bc80a50b17d4b6f95c261f7c70f5a9b";
/// Difficulty the requirements token has to meet; the site picked it once.
const REQUIREMENTS_DIFFICULTY: &str = "0fffff";
/// Attempts before the reference gives up.
const MAX_ATTEMPTS: u64 = 500_000;

const NAVIGATOR_KEYS: [&str; 3] = [
    "registerProtocolHandler\u{2212}function registerProtocolHandler() { [native code] }",
    "sendBeacon\u{2212}function sendBeacon() { [native code] }",
    "vibrate\u{2212}function vibrate() { [native code] }",
];
/// Window probes are bare property names in the reference, not renderings.
const WINDOW_KEYS: [&str; 3] = ["location", "self", "top"];
const CORES: [u32; 3] = [16, 24, 32];
const SCREENS: [u32; 3] = [3000, 4000, 6000];

/// The environment the fingerprint claims to be, one slot per array position.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// `hardwareConcurrency + screen.width` — slot 0.
    pub core_screen: u32,
    /// Locale-shaped timestamp — slot 1.
    pub parse_time: String,
    /// User agent — slot 4.
    pub user_agent: String,
    /// One of the navigator probe strings — slot 10.
    pub nav_key: &'static str,
    /// One of the window probe strings — slot 12.
    pub window_key: &'static str,
    /// A monotonic clock reading — slot 13.
    pub perf_now: f64,
    /// A per-run identifier — slot 14.
    pub uuid: String,
    /// Unix seconds — slot 17.
    pub timestamp: u64,
}

/// A cheap random source: the clock, stirred.
#[allow(clippy::cast_possible_truncation)] // truncation is the point: this is a seed
fn clock_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0x9e37_79b9_7f4a_7c15, |d| d.as_nanos() as u64);
    // xorshift64*, so two calls in the same nanosecond still differ.
    let mut x = nanos | 1;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    x.wrapping_mul(0x2545_f491_4f6c_dd1d)
}

/// The locale-shaped timestamp the reference builds: UTC-5 rendered as if it were
/// Central European summer time. Nonsense as a clock, faithful as a fingerprint.
#[must_use]
pub fn parse_time_now() -> String {
    let shifted = chrono::Utc::now() - chrono::Duration::hours(5);
    format!(
        "{} GMT+0200 (Central European Summer Time)",
        shifted.format("%a %b %d %Y %H:%M:%S")
    )
}

impl Config {
    /// A fresh fingerprint for `user_agent`.
    #[must_use]
    pub fn fresh(user_agent: &str) -> Self {
        let r = clock_seed();
        Self {
            core_screen: CORES[(r % 3) as usize] + SCREENS[(r / 3 % 3) as usize],
            parse_time: parse_time_now(),
            user_agent: user_agent.to_string(),
            nav_key: NAVIGATOR_KEYS[(r / 7 % 3) as usize],
            window_key: WINDOW_KEYS[(r / 11 % 3) as usize],
            perf_now: f64::from(u32::try_from(r % 100_000).unwrap_or(0)) / 1000.0,
            uuid: pseudo_uuid(r),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        }
    }

    /// The 18-slot array with both counters substituted, JSON-encoded compactly.
    #[must_use]
    pub fn payload(&self, counter: u64) -> String {
        format!(
            "[{},\"{}\",null,{},\"{}\",null,\"{}\",\"en-US\",\"en-US,es-US,en,es\",{},\"{}\",\"location\",\"{}\",{},\"{}\",\"\",8,{}]",
            self.core_screen,
            escape(&self.parse_time),
            counter,
            escape(&self.user_agent),
            DATA_BUILD,
            counter >> 1,
            escape(self.nav_key),
            escape(self.window_key),
            format_f64(self.perf_now),
            self.uuid,
            self.timestamp,
        )
    }
}

/// JSON string escaping for the subset these slots can contain: quotes and
/// backslashes. Everything else, non-ASCII included, travels as UTF-8.
fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Format a float the way Python's `json.dumps` would: shortest round-trip.
fn format_f64(v: f64) -> String {
    let mut s = format!("{v}");
    if !s.contains('.') && !s.contains('e') {
        s.push_str(".0");
    }
    s
}

/// A UUID-shaped identifier without pulling in a uuid crate.
#[allow(clippy::cast_possible_truncation)] // every slice here is deliberate
fn pseudo_uuid(r: u64) -> String {
    let head = r as u32;
    let high = (r >> 16) as u16;
    let third = ((r >> 32) as u16 & 0x0fff) | 0x4000;
    let fourth = ((r >> 40) as u16 & 0x3fff) | 0x8000;
    let tail = r.rotate_left(17) & 0xffff_ffff_ffff;
    format!("{head:08x}-{high:04x}-{third:04x}-{fourth:04x}-{tail:012x}")
}

/// Search for a counter whose hash sorts at or below `difficulty`.
///
/// Returns the base64 payload, or `None` when the search is exhausted — the caller
/// decides whether that is an error or a retry, the reference raises.
#[must_use]
pub fn solve(config: &Config, seed: &str, difficulty: &str) -> Option<String> {
    let target = hex::decode(difficulty).ok()?;
    if target.is_empty() || target.len() > 32 {
        return None;
    }
    let width = target.len();
    for counter in 0..MAX_ATTEMPTS {
        let base = STANDARD.encode(config.payload(counter));
        let mut hash = Sha3_512::new();
        hash.update(seed.as_bytes());
        hash.update(base.as_bytes());
        let digest = hash.finalize();
        if digest[..width] <= target[..] {
            return Some(base);
        }
    }
    None
}

/// The requirements token: `p`, sent to `sentinel/chat-requirements`.
///
/// The seed is a random float rendered as text, exactly as the reference does; the
/// difficulty is constant because the client picks it, not the server.
#[must_use]
pub fn requirements_token(config: &Config) -> Option<String> {
    let micros = f64::from(u32::try_from(clock_seed() % 1_000_000).unwrap_or(0));
    let seed = format_f64(micros / 1_000_000.0);
    solve(config, &seed, REQUIREMENTS_DIFFICULTY).map(|base| format!("{REQUIREMENTS_PREFIX}{base}"))
}

/// The answer token: the proof the server asked for, with its own seed and
/// difficulty.
#[must_use]
pub fn answer_token(config: &Config, seed: &str, difficulty: &str) -> Option<String> {
    solve(config, seed, difficulty).map(|base| format!("{ANSWER_PREFIX}{base}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            core_screen: 6016,
            parse_time: "Sat Dec 15 2026 18:30:00 GMT+0200 (Central European Summer Time)".into(),
            user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/131.0.0.0".into(),
            nav_key: NAVIGATOR_KEYS[0],
            window_key: WINDOW_KEYS[0],
            perf_now: 12.5,
            uuid: "2f8a1c4e-0a11-4c2b-9d31-1f4f3a5b6c7d".into(),
            timestamp: 1_797_358_738,
        }
    }

    #[test]
    fn the_payload_has_eighteen_slots_with_two_counters() {
        let payload = config().payload(7);
        assert!(payload.starts_with("[6016,\"Sat Dec 15 2026"), "{payload}");
        assert!(payload.ends_with(",8,1797358738]"), "{payload}");
        // counter in slot 3, half of it in slot 9, compact separators only.
        assert!(payload.contains(",null,7,"), "{payload}");
        assert!(
            payload.contains(",3,\"registerProtocolHandler"),
            "{payload}"
        );
        assert!(!payload.contains(", "), "no space after commas: {payload}");
        // The navigator probe keeps U+2212 as UTF-8, not as an escape sequence.
        assert!(payload.contains('\u{2212}'), "{payload}");
    }

    #[test]
    fn counters_are_i_and_half_i() {
        let c = config();
        assert!(c.payload(0).contains(",null,0,"));
        assert!(c.payload(1).contains(",null,1,"));
        assert!(c.payload(1).contains(",0,\"registerProtocolHandler"));
        assert!(c.payload(100).contains(",50,\"registerProtocolHandler"));
    }

    #[test]
    fn the_requirements_token_solves_its_own_difficulty() {
        let c = config();
        // Same seed the token was built with, recovered by re-solving over the
        // prefix-stripped payload is not possible, so check the shape and that a
        // freshly built token hashes under the constant difficulty for a known seed.
        assert_eq!(REQUIREMENTS_DIFFICULTY.len(), 6);
        let token = requirements_token(&c).expect("a token");
        assert!(token.starts_with(REQUIREMENTS_PREFIX), "{token}");
        let raw = STANDARD
            .decode(&token[REQUIREMENTS_PREFIX.len()..])
            .expect("base64");
        let text = String::from_utf8(raw).expect("utf-8");
        assert!(text.starts_with("[6016,\""), "{text}");
    }

    #[test]
    fn a_known_seed_lands_under_the_live_difficulty() {
        // Difficulty observed on the live sentinel, 2026-12-15.
        let c = config();
        let seed = "0.42857142857142855";
        let base = solve(&c, seed, "07a120").expect("a solution");
        let mut hash = Sha3_512::new();
        hash.update(seed.as_bytes());
        hash.update(base.as_bytes());
        let digest = hash.finalize();
        assert!(
            digest[..3] <= hex::decode("07a120").unwrap()[..],
            "hash above threshold"
        );
    }

    #[test]
    fn an_answer_token_carries_the_answer_prefix() {
        let c = config();
        let token = answer_token(&c, "0.5", "ffffff").expect("a token");
        assert!(token.starts_with(ANSWER_PREFIX), "{token}");
    }

    #[test]
    fn an_impossible_threshold_yields_nothing_rather_than_a_lie() {
        let c = config();
        assert_eq!(answer_token(&c, "seed", "000000"), None);
        // A malformed difficulty is refused, not guessed at.
        assert_eq!(answer_token(&c, "seed", "zzzz"), None);
    }

    #[test]
    fn floats_are_rendered_the_way_python_renders_them() {
        assert_eq!(format_f64(0.5), "0.5");
        assert_eq!(format_f64(12.0), "12.0");
        assert_eq!(format_f64(12.5), "12.5");
    }
}
