//! Code every leaf needs and none of them should own twice.
//!
//! The leaf boundary is real: each site has its own wire, its own account shape
//! and its own breakage. What is *not* site-specific is the layer above it —
//! how an OpenAI `tools` array is described to a model that has no function
//! calling, how a tool call is read back out of prose, and how a conversation
//! continues after a `role: tool` message. That logic was written once, for
//! Grok, and is correct for every web endpoint that lacks native tools — Gemini
//! and `ChatGPT` both lack them — so it lives here rather than being copied into
//! their leaves.
//!
//! Rule: a leaf may import from here, this module may never import from a leaf.

pub(crate) mod availability;
pub(crate) mod completion;
pub mod toolbridge;
