//! gemini.google.com as a leaf.
//!
//! One leaf, four files, and each has a single job:
//!
//! - `models` — which ids this engine exposes and what the site calls them. When
//!   Google reshuffles its model tickets, this is the only file that changes.
//! - `web` — the wire: the page's tokens, the payload, the frame parser. When the
//!   site changes its request, this is the only file that changes, and its tests
//!   pin every field position.
//! - `config` — the accounts, with secrets that cannot leak into logs.
//! - `chat` — the translation to and from the OpenAI shape.
//!
//! There is no third-party web client here: the maintained ones are the reference
//! for the contract (see `web.rs`), not a dependency to inherit staleness from.

pub mod chat;
pub mod config;
pub mod error;
pub mod models;
pub mod web;
