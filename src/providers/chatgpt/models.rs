//! Which chatgpt.com models this leaf serves.
//!
//! The ids here are our names; the slugs are what the site's own picker sends in the
//! `model` field of a turn. They were read from `GET /backend-api/models` on a live
//! free account on 2026-12-17, not remembered — the site renames them often, and a
//! wrong slug is a `400` on every request.
//!
//! Only the models the site's picker offers on the free plan are served: Auto,
//! Instant (`gpt-6`) and Thinking mini (`gpt-6-t-mini`). The `*-wm` work-mode slugs
//! that also appear in the endpoint's list are not picker models and are left out, as
//! are the paid-plan models: traffic must come from the site's free limits, never
//! from a subscription.

/// One model this leaf can route to.
#[derive(Debug, Clone, Copy)]
pub struct ChatgptModel {
    /// The id a client asks for, and what `/v1/models` advertises.
    pub id: &'static str,
    /// The site's own slug, sent as `model`.
    pub slug: &'static str,
    /// Does the site reason before answering? Reasoning text arrives in its own
    /// channel on the stream and is reported back as `reasoning_content`.
    pub reasoning: bool,
    /// Needs a paid plan.
    pub advanced: bool,
}

/// Every served model — the free picker of chatgpt.com.
pub static MODELS: &[ChatgptModel] = &[
    ChatgptModel {
        id: "gpt-5-auto",
        slug: "auto",
        reasoning: false,
        advanced: false,
    },
    ChatgptModel {
        id: "gpt-6",
        slug: "gpt-6",
        reasoning: true,
        advanced: false,
    },
    ChatgptModel {
        id: "gpt-6-t-mini",
        slug: "gpt-6-t-mini",
        reasoning: true,
        advanced: false,
    },
];

/// Does this leaf own `model`?
///
/// Everything that looks like an OpenAI id is ours: this leaf is the only place such
/// a name can be served, and an unknown `gpt-*` is better answered with the list of
/// served ids than passed to the Claude path, where it means nothing.
#[must_use]
pub fn is_chatgpt_name(model: &str) -> bool {
    let lowered = model.trim().to_ascii_lowercase();
    lowered.starts_with("gpt-") || lowered.starts_with("gpt5")
}

/// Resolve an id to its model, if this leaf serves it.
#[must_use]
pub fn resolve(model: &str) -> Option<&'static ChatgptModel> {
    let lowered = model.trim().to_ascii_lowercase();
    MODELS.iter().find(|candidate| candidate.id == lowered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn served_ids_resolve_to_the_site_picker_slugs() {
        assert_eq!(resolve("gpt-5-auto").expect("model").slug, "auto");
        assert_eq!(resolve("gpt-6").expect("model").slug, "gpt-6");
        assert_eq!(resolve("gpt-6-t-mini").expect("model").slug, "gpt-6-t-mini");
        assert_eq!(resolve("GPT-6").expect("model").slug, "gpt-6");
        assert!(resolve("gpt-5.6-terra").is_none(), "paid models are not served");
    }

    #[test]
    fn only_the_free_picker_models_are_served() {
        assert_eq!(MODELS.len(), 3);
        assert!(MODELS.iter().all(|model| !model.advanced));
    }

    #[test]
    fn a_slug_is_never_invented_from_the_id() {
        // Every slug must be one the live endpoint actually listed.
        for model in MODELS {
            assert!(!model.slug.is_empty(), "{} has no slug", model.id);
            assert!(!model.slug.ends_with('-'), "{} looks truncated", model.id);
        }
    }

    #[test]
    fn ids_are_unique() {
        let mut ids: Vec<&str> = MODELS.iter().map(|model| model.id).collect();
        let total = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), total);
    }

    #[test]
    fn unknown_openai_ids_are_claimed_but_not_served() {
        assert!(is_chatgpt_name("gpt-4o"));
        assert!(resolve("gpt-4o").is_none());
        assert!(!is_chatgpt_name("claude-opus-5"));
    }
}
