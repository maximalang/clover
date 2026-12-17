use axum::body::Body;
use colored::{ColoredString, Colorize};
use tokio::spawn;
use tracing::error;
use wreq::{Client, Proxy};
use wreq_util::Profile;

use crate::{
    config::{CLEWDR_CONFIG, LOG_DIR},
    error::ClewdrError,
};

/// Helper function to format a boolean value as "Enabled" or "Disabled"
#[must_use]
pub fn enabled(flag: bool) -> ColoredString {
    if flag {
        "Enabled".green()
    } else {
        "Disabled".red()
    }
}

/// Helper function to print out JSON to a file in the log directory
///
/// # Arguments
/// * `json` - The JSON object to serialize and output
/// * `file_name` - The name of the file to write in the log directory
pub fn print_out_json(json: impl serde::ser::Serialize, file_name: &str) {
    if CLEWDR_CONFIG.load().no_fs {
        return;
    }
    let text = serde_json::to_string_pretty(&json).unwrap_or_default();
    print_out_text(text, file_name);
}

/// Helper function to print out text to a file in the log directory
///
/// # Arguments
/// * `text` - The text content to write
/// * `file_name` - The name of the file to write in the log directory
pub fn print_out_text(text: String, file_name: &str) {
    if CLEWDR_CONFIG.load().no_fs {
        return;
    }
    let path = LOG_DIR.join(file_name);
    spawn(async move {
        if let Some(dir) = path.parent()
            && let Err(e) = tokio::fs::create_dir_all(dir).await
        {
            error!("Failed to create log directory {}: {}", dir.display(), e);
            return;
        }
        if let Err(e) = tokio::fs::write(&path, text).await {
            error!("Failed to write log file {}: {}", path.display(), e);
        }
    });
}

/// Browser profiles an account may be pinned to.
///
/// Every entry must be a *recent* Chrome: the sites in front of these leaves look
/// at the request shape, so a client claiming an ancient version stands out more
/// than one claiming a slightly older build.
const ACCOUNT_PROFILES: [Profile; 4] = [
    Profile::Chrome149,
    Profile::Chrome148,
    Profile::Chrome147,
    Profile::Chrome145,
];

/// Names of [`ACCOUNT_PROFILES`], in the same order.
///
/// `Profile` has no `Debug` or `PartialEq`, so the tests and the logs need a
/// printable handle for the same choice. Keeping the two lists adjacent and the
/// same length is the price of that; a test checks it.
const ACCOUNT_PROFILE_NAMES: [&str; 4] = ["chrome149", "chrome148", "chrome147", "chrome145"];

/// The one profile an account keeps for its whole life.
///
/// The anti-block rule is "one account, one fingerprint, forever": a cookie that
/// changes its TLS fingerprint between requests looks like the same session being
/// replayed from several machines, which is exactly the pattern the sites flag.
/// Deriving the profile from the cookie makes it stable across restarts without
/// storing anything extra, and spreads different accounts across profiles so the
/// pool does not look like one browser wearing many hats.
#[must_use]
pub fn profile_for_account(seed: &str) -> Profile {
    ACCOUNT_PROFILES[profile_index(seed)]
}

/// The printable name of the profile an account is pinned to.
#[must_use]
pub fn profile_name_for_account(seed: &str) -> &'static str {
    ACCOUNT_PROFILE_NAMES[profile_index(seed)]
}

fn profile_index(seed: &str) -> usize {
    // FNV-1a: small, dependency-free, and stable across releases — the whole point
    // is that this mapping never changes for an existing account.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in seed.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let buckets = u64::try_from(ACCOUNT_PROFILES.len()).unwrap_or(1);
    usize::try_from(hash % buckets).unwrap_or_default()
}

/// Build an HTTP client, optionally behind `proxy`, pretending to be `emulation`.
///
/// # Errors
/// If the TLS backend or the proxy configuration cannot be initialised.
pub fn build_http_client(proxy: Option<&Proxy>, emulation: Profile) -> Result<Client, wreq::Error> {
    let mut builder = Client::builder().cookie_store(true).emulation(emulation);
    if let Some(proxy) = proxy {
        builder = builder.proxy(proxy.to_owned());
    }
    builder.build()
}

/// Timezone for the API
pub const TIME_ZONE: &str = "America/New_York";

/// Re-wrap an upstream response as an axum response, preserving status,
/// headers and the body stream.
///
/// # Errors
/// If the response cannot be assembled from the upstream status and body.
///
/// # Panics
/// If the builder is already in an error state when its headers are taken.
/// Only the status has been set at that point, so this cannot happen.
pub fn forward_response(in_: wreq::Response) -> Result<http::Response<Body>, ClewdrError> {
    let status = in_.status();
    let header = in_.headers().to_owned();
    let stream = in_.bytes_stream();
    let mut res = http::Response::builder().status(status);

    let headers = res.headers_mut().unwrap();
    for (key, value) in header {
        if let Some(key) = key {
            headers.insert(key, value);
        }
    }

    Ok(res.body(Body::from_stream(stream))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_account_keeps_the_same_profile_for_ever() {
        // The whole anti-block rule rests on this: the same cookie must produce the
        // same fingerprint on every request, in every process, forever.
        let seed = "sessionKey=synthetic-seed-for-profile-tests";
        let first = profile_name_for_account(seed);
        for _ in 0..100 {
            assert_eq!(first, profile_name_for_account(seed));
        }
    }

    #[test]
    fn different_accounts_spread_across_profiles() {
        let mut seen = std::collections::HashSet::new();
        for index in 0..32 {
            seen.insert(profile_name_for_account(&format!("cookie-{index}")));
        }
        assert!(
            seen.len() >= 3,
            "32 accounts collapsed into {} profiles; the pool would look like one browser",
            seen.len()
        );
    }

    #[test]
    fn the_mapping_is_pinned() {
        // Guards against a refactor silently reshuffling every existing account's
        // fingerprint, which is the one thing that must never happen: an account
        // that changes fingerprint looks like a stolen session.
        assert_eq!(
            profile_name_for_account("sessionKey=synthetic-seed-for-profile-tests"),
            {
                let hash = "sessionKey=synthetic-seed-for-profile-tests"
                    .bytes()
                    .fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
                        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
                    });
                ACCOUNT_PROFILE_NAMES[(hash % 4) as usize]
            }
        );
    }

    #[test]
    fn the_name_table_lines_up_with_the_profile_table() {
        assert_eq!(ACCOUNT_PROFILES.len(), ACCOUNT_PROFILE_NAMES.len());
    }
}
