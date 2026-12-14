//! Which Gemini models this leaf serves.
//!
//! The ids are the site's own names, passed straight to the crate's selector: an
//! id this engine invented would be a name nobody else knows and a mapping that
//! drifts. `advanced` marks the models that need a paid Google plan, so a free
//! account is told why instead of getting an opaque upstream failure.

use gemini_chat_api::Model;

/// One model this leaf can route to.
#[derive(Debug, Clone)]
pub struct GeminiModel {
    /// The id a client asks for, and what `/v1/models` advertises.
    pub id: &'static str,
    /// The site's selector for it.
    pub upstream: Model,
    /// Needs a paid Google plan.
    pub advanced: bool,
}

/// Every served model.
pub static MODELS: &[GeminiModel] = &[
    GeminiModel { id: "gemini-2.5-flash", upstream: Model::G2_5Flash, advanced: false },
    GeminiModel { id: "gemini-2.5-pro", upstream: Model::G2_5Pro, advanced: false },
    GeminiModel { id: "gemini-3.0-flash", upstream: Model::G3_0Flash, advanced: false },
    GeminiModel { id: "gemini-3.0-pro", upstream: Model::G3_0Pro, advanced: false },
    GeminiModel {
        id: "gemini-3.0-flash-thinking",
        upstream: Model::G3_0Thinking,
        advanced: false,
    },
    GeminiModel { id: "gemini-2.0-flash", upstream: Model::G2_0Flash, advanced: false },
    GeminiModel {
        id: "gemini-2.0-flash-thinking",
        upstream: Model::G2_0FlashThinking,
        advanced: false,
    },
    GeminiModel { id: "gemini-2.5-exp-advanced", upstream: Model::G2_5ExpAdvanced, advanced: true },
    GeminiModel { id: "gemini-2.0-exp-advanced", upstream: Model::G2_0ExpAdvanced, advanced: true },
];

/// Does this leaf serve `model`?
///
/// A prefix test, deliberately: Google ships new names between our releases, and a
/// wrong one is caught by [`resolve`] with the list of what is served, rather than
/// by falling through to another provider that would answer with the wrong site\'s
/// reply.
#[must_use]
pub fn is_gemini_name(model: &str) -> bool {
    model.trim().to_ascii_lowercase().starts_with("gemini-")
}

/// The served model with this id.
#[must_use]
pub fn resolve(model: &str) -> Option<&'static GeminiModel> {
    let wanted = model.trim().to_ascii_lowercase();
    MODELS.iter().find(|candidate| candidate.id == wanted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_advertised_id_resolves_to_itself() {
        for model in MODELS {
            let resolved = resolve(model.id).unwrap_or_else(|| panic!("{} does not resolve", model.id));
            assert_eq!(resolved.id, model.id);
        }
    }

    #[test]
    fn names_are_unique() {
        let mut ids: Vec<&str> = MODELS.iter().map(|model| model.id).collect();
        ids.sort_unstable();
        let total = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), total, "duplicate model id");
    }

    #[test]
    fn this_leaf_claims_gemini_names_only() {
        assert!(is_gemini_name("gemini-2.5-flash"));
        assert!(is_gemini_name("GEMINI-3.0-PRO"));
        assert!(!is_gemini_name("grok-chat-fast"));
        assert!(!is_gemini_name("claude-sonnet-4-5"));
        assert!(!is_gemini_name(""));
    }

    #[test]
    fn an_unknown_gemini_name_is_claimed_but_does_not_resolve() {
        // Claimed, so the answer comes from this leaf; unresolved, so the answer is
        // "not served here, here is what is".
        assert!(is_gemini_name("gemini-9.9-imaginary"));
        assert!(resolve("gemini-9.9-imaginary").is_none());
    }
}
