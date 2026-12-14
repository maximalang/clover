//! Grok leaf: grok.com web sessions behind the OpenAI chat API.
//!
//! The Claude leaf in [`crate::providers::claude`] owns the Anthropic wire and
//! speaks to claude.ai through it. Grok is the opposite shape: the site has no
//! public API at all, only the JSON its own web client posts
//! (`/rest/app-chat/conversations/new`) and the SSE stream that comes back. So
//! this leaf keeps OpenAI's vocabulary end to end — the request arrives as
//! [`crate::types::openai::ChatCompletionRequest`], the response leaves as
//! OpenAI chunks — and the site's dialect lives entirely inside this module.
//!
//! Two consequences worth stating, because they drive the file layout:
//!
//! * Nothing here converts to or from Anthropic types. A round trip through
//!   `CreateMessageParams` would lose exactly the thing this leaf exists for:
//!   OpenAI's assistant `tool_calls` + `role: "tool"` pair, which is what the
//!   site's own client sends and what the model answers.
//! * The wire is undocumented and changes without notice. Anything that knows a
//!   field name (`modelName`, `disableSearch`, the SSE frame shape) is confined
//!   to [`client`], [`stream`] and [`tools`], so a site change is a change to
//!   those files and not to the routing, the config or the tests.
//!
//! Files:
//!
//! * [`config`] — accounts, cookie normalisation, fingerprint pinning.
//! * [`models`] — public model ids and their upstream `modelName`/`modelMode`.
//! * [`client`] — the HTTP call itself: headers, body, statsig, errors.
//! * [`stream`] — SSE frames in, OpenAI chunks out.
//! * [`tools`] — tool definitions down, tool calls and their continuations up.
//! * [`state`] — per-account in-flight limit, backoff and conversation state.

pub mod chat;
pub mod client;
pub mod config;
pub mod error;
pub mod models;
pub mod state;
pub mod stream;

/// The tool bridge used to live here. It was never Grok-specific: it describes
/// `tools` to a model with no function calling and reads calls back out of the
/// answer, which is what every web endpoint needs. A re-export, so this leaf's
/// code and the modules that reference `providers::grok::tools` keep working
/// while the file itself sits in [`crate::providers::shared`].
pub use crate::providers::shared::toolbridge as tools;
