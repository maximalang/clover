//! gemini.google.com as a leaf.
//!
//! The wire is handled by the `gemini-chat-api` crate (MIT, pinned), which speaks
//! the `StreamGenerate` endpoint, parses the `)]\'}` frame and keeps conversation
//! ids. This module is the adapter: it owns the accounts, the model names this
//! engine exposes, and the translation to and from the OpenAI shape.
//!
//! Why a dependency instead of a port: see `docs/adr-0001-leaf-dependencies.md`.
//! The known cost is that the crate brings its own HTTP stack (`reqwest`), so a
//! Gemini account does not inherit this engine's fingerprint policy. It is written
//! down there, with the tripwire that moves this leaf onto `wreq` if it ever
//! matters.

pub mod chat;
pub mod config;
pub mod error;
pub mod models;
