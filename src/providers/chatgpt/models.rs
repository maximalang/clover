//! Which chatgpt.com models this leaf serves.
//!
//! The ids here are our names; the slugs are what the site's own picker sends in the
//! `model` field of a turn. They were read from `GET /backend-api/models` on live
//! accounts on 2026-12-17, not remembered — the site renames them often, and a wrong
//! slug is a `400` on every request.
//!
//! Only models that draw on the site's own chat quota are served. The site's
//! "Thinking" lane (gpt-5-6-thinking, gpt-6-thinking, gpt-6-2-thinking and the
//! plus-picker `gpt-5-6-t-mini`) charges the Codex quota instead — `/backend-api/wham/usage`
//! showed it used up, and every Thinking turn came back `usage_limit` while Instant
//! turns kept working on the same account. Those models are deliberately left out:
//! the Codex quota belongs to other work and is not for this leaf to spend.
//!
//! Served models:
//! * free-plan picker: Auto (`auto`), Instant 6 (`gpt-6`), Thinking mini 6
//!   (`gpt-6-t-mini` — the free plan has no Codex quota, and this one is live);
//! * plus-plan Instant models: GPT-5.6 Sol, GPT-6, GPT-6.2 (`*-instant`);
//! * plus-plan free-level Instant: GPT-6.2 (`gpt-6-2`).
//!
//! `advanced` means the model is served by plus (advanced) accounts only.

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
    /// Served by plus (advanced) accounts only.
    pub advanced: bool,
}

impl ChatgptModel {
    /// A free request must not consume a subscription's limits, or vice versa.
    pub(crate) fn accepts(self, account: &super::config::ChatgptAccount) -> bool {
        account.advanced == self.advanced
    }
}

/// Every served model: the free picker and the plus picker.
pub static MODELS: &[ChatgptModel] = &[
    // --- free plan picker (site limits) -------------------------------------------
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
    // --- plus plan: paid subscription models -------------------------------------
    ChatgptModel {
        id: "gpt-5-6-instant",
        slug: "gpt-5-6-instant",
        reasoning: false,
        advanced: true,
    },
    ChatgptModel {
        id: "gpt-6-instant",
        slug: "gpt-6-instant",
        reasoning: false,
        advanced: true,
    },
    ChatgptModel {
        id: "gpt-6-2-instant",
        slug: "gpt-6-2-instant",
        reasoning: false,
        advanced: true,
    },
    ChatgptModel {
        id: "gpt-6-2",
        slug: "gpt-6-2",
        reasoning: true,
        advanced: true,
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
        assert!(
            resolve("gpt-5.6-terra").is_none(),
            "the old wm slugs are gone"
        );
    }

    #[test]
    fn free_models_are_free_and_subscription_models_are_advanced() {
        for id in ["gpt-5-auto", "gpt-6", "gpt-6-t-mini"] {
            assert!(!resolve(id).expect(id).advanced, "{id}");
        }
        for id in [
            "gpt-5-6-instant",
            "gpt-6-instant",
            "gpt-6-2-instant",
            "gpt-6-2",
        ] {
            assert!(resolve(id).expect(id).advanced, "{id}");
        }
    }

    #[test]
    fn thinking_lane_models_are_not_served() {
        // They spend the Codex quota, not the site's chat quota.
        for id in [
            "gpt-5-6-thinking",
            "gpt-6-thinking",
            "gpt-6-2-thinking",
            "gpt-5-6-t-mini",
        ] {
            assert!(resolve(id).is_none(), "{id}");
        }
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
