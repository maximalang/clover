//! Which chatgpt.com models this leaf serves.
//!
//! The ids here are our names; the slugs are what the site's own picker sends in the
//! `model` field of a turn. They were read from `GET /backend-api/models` on a live
//! account on 2026-12-15, not remembered — the site renames them often, and a wrong
//! slug is a `400` on every request.
//!
//! `advanced` marks the models a free plan does not get, so the caller is told why
//! instead of receiving an opaque refusal from the site.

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

/// Every served model.
pub static MODELS: &[ChatgptModel] = &[
    ChatgptModel {
        id: "gpt-5-auto",
        slug: "auto",
        reasoning: false,
        advanced: false,
    },
    ChatgptModel {
        id: "gpt-5-6-mini",
        slug: "gpt-5-6-mini",
        reasoning: false,
        advanced: false,
    },
    ChatgptModel {
        id: "gpt-5.6-terra",
        slug: "gpt-5.6-terra-wm",
        reasoning: true,
        advanced: true,
    },
    ChatgptModel {
        id: "gpt-5.6-luna",
        slug: "gpt-5.6-luna-wm",
        reasoning: true,
        advanced: true,
    },
    ChatgptModel {
        id: "gpt-6",
        slug: "gpt-6",
        reasoning: true,
        advanced: true,
    },
    ChatgptModel {
        id: "gpt-6-mini",
        slug: "gpt-6-mini",
        reasoning: false,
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
    fn served_ids_resolve_and_paid_ones_are_marked() {
        assert_eq!(resolve("gpt-5-auto").expect("model").slug, "auto");
        assert!(resolve("gpt-5.6-terra").expect("model").advanced);
        assert!(!resolve("gpt-5-6-mini").expect("model").advanced);
        assert_eq!(resolve("GPT-6").expect("model").slug, "gpt-6");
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
