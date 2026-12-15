//! chatgpt.com leaf: proof-of-work, the sentinel handshake, and the turn.
//!
//! Provenance (ADR-0001): the protocol is ported from `xtekky/gpt4free`
//! (`g4f/Provider/openai/proofofwork.py`, `g4f/Provider/openai/turnstile_vm.py`,
//! `g4f/Provider/needs_auth/OpenaiChat.py`), MIT, read 2026-12-15 at `main`.
//! The code here is ours; the wire facts are theirs.

pub mod pow;
