//! One engine, several sites, and the smallest seam that keeps them apart.
//!
//! Each site behind the engine is a *leaf*: claude.ai, grok.com, and — next —
//! gemini.google.com and chatgpt.com. A leaf owns its transport, its accounts and
//! its model names; the engine owns routing, the OpenAI-compatible edge and the
//! account store.
//!
//! The rule this file exists to enforce: **adding a leaf must not require editing
//! the dispatcher**. The dispatcher asks [`leaf_for`] which leaf claims a model and
//! hands over; a new site is a new module plus one entry in [`LEAVES`]. Anything
//! more invites the same code being copied four times with four different bugs.

use async_trait::async_trait;

use crate::error::ClewdrError;

pub mod chatgpt;
pub mod claude;
pub mod gemini;
pub mod grok;
pub mod shared;

#[async_trait]
pub trait LLMProvider: Send + Sync {
    type Request: Send;
    type Output: Send;

    async fn invoke(&self, request: Self::Request) -> Result<Self::Output, ClewdrError>;
}

/// What a leaf declares so the engine can route to it.
pub struct LeafSpec {
    /// Name used in `/healthz`, logs and the account API.
    pub name: &'static str,
    /// Does this leaf serve `model`? Must be cheap and pure.
    pub owns: fn(&str) -> bool,
}

/// Every routed leaf, in claim order.
///
/// Grok is listed first only because its model names are a strict prefix and
/// cannot collide with Claude's; a leaf with a broader rule belongs at the end.
pub static LEAVES: &[LeafSpec] = &[
    LeafSpec {
        name: "grok",
        owns: grok::models::is_grok_name,
    },
    LeafSpec {
        name: "gemini",
        owns: gemini::models::is_gemini_name,
    },
    LeafSpec {
        name: "chatgpt",
        owns: chatgpt::models::is_chatgpt_name,
    },
];

/// The leaf that claims `model`, if any.
///
/// `None` means "no leaf claimed this model" — the caller keeps its historical
/// behaviour and lets the Claude path decide, including rejecting the model. That
/// keeps an unknown name a `404`-ish answer from Claude rather than a new error
/// invented here.
#[must_use]
pub fn leaf_for(model: &str) -> Option<&'static LeafSpec> {
    LEAVES.iter().find(|leaf| (leaf.owns)(model))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grok_claims_its_own_models() {
        for model in ["grok-chat-fast", "grok-chat-auto", "grok-chat-heavy"] {
            assert_eq!(
                leaf_for(model).map(|leaf| leaf.name),
                Some("grok"),
                "{model}"
            );
        }
    }

    #[test]
    fn claude_models_stay_with_the_claude_path() {
        for model in [
            "claude-sonnet-4-5",
            "claude-opus-5",
            "claude-3-5-haiku-latest",
        ] {
            assert!(leaf_for(model).is_none(), "{model} must not be claimed");
        }
    }

    #[test]
    fn unknown_models_are_not_claimed() {
        // An OpenAI-looking id belongs to the chatgpt leaf even when it serves no
        // such model: the leaf answers with the list of ids it does serve, which is
        // more useful than handing the name to a path that means nothing by it.
        assert_eq!(leaf_for("gpt-4o").map(|leaf| leaf.name), Some("chatgpt"));
        assert!(leaf_for("").is_none());
    }

    #[test]
    fn gemini_claims_its_own_models() {
        for model in ["gemini-2.5-flash", "gemini-3.0-pro", "GEMINI-2.0-flash"] {
            assert_eq!(
                leaf_for(model).map(|leaf| leaf.name),
                Some("gemini"),
                "{model}"
            );
        }
    }

    #[test]
    fn every_leaf_is_named_once() {
        let mut names: Vec<&str> = LEAVES.iter().map(|leaf| leaf.name).collect();
        names.sort_unstable();
        let unique = names.len();
        names.dedup();
        assert_eq!(names.len(), unique, "duplicate leaf name in LEAVES");
    }
}
