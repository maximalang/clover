//! chatgpt.com as a leaf.
//!
//! One leaf, five files, each with a single job:
//!
//! - `models` — which ids this engine exposes and the site slug behind each.
//! - `pow` — the site's proof-of-work, ported from the reference and tested against
//!   a live difficulty.
//! - `wire` — the session token, the sentinel handshake and the turn, taken from the
//!   live contract of a maintained web client (see the module header for provenance).
//! - `config` — the accounts, with secrets that cannot leak into logs.
//! - `chat` — the translation to and from the OpenAI shape.
//!
//! No browser and no external engine: the whole path was replayed from a plain HTTP
//! client against our own account before this module existed.

pub mod chat;
pub mod config;
pub mod error;
pub mod models;
pub mod pow;
pub mod wire;
