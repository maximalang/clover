//! Public model catalogue for the Grok leaf.
//!
//! grok.com has no model ids on the web API. The request body carries
//! `modelName` *and* `modelMode`, and the pair is what picks the product the
//! site runs: `fast` is the plain chat, `auto`/`expert` need a Super tier
//! account, `heavy` needs the Heavy one. Clients speak OpenAI, which only knows
//! a `model` string, so we publish one id per product and keep the mapping in
//! one table — that is the whole seam between a model name and the wire.
//!
//! The ids are the ones the Go reference (`chenyme/grok2api`) publishes, so a
//! client written against that gateway works here without a config change.

/// Subscription tier grok.com wants for a product, in ascending order.
///
/// Kept because selection is not entirely ours: a request for `heavy` from a
/// Basic account is rejected upstream, and saying so up front beats forwarding
/// a call that can only 403.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum GrokTier {
    /// Free / Basic web account.
    Basic,
    /// Super tier.
    Super,
    /// Heavy tier.
    Heavy,
}

impl Default for GrokTier {
    /// A web account with no subscription is the common case, and the one that
    /// must never be flattered into asking for products it cannot have.
    fn default() -> Self {
        Self::Basic
    }
}

impl GrokTier {
    /// Human name used in the error a client sees when the account is too low.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::Super => "super",
            Self::Heavy => "heavy",
        }
    }
}

/// One row of the catalogue.
#[derive(Debug, Clone, Copy)]
pub struct GrokModel {
    /// Id a client puts in `model`.
    pub id: &'static str,
    /// Value of the `modelName` field upstream.
    pub upstream_model: &'static str,
    /// Value of the `modelMode` field upstream.
    pub mode: &'static str,
    /// Lowest tier that can call it.
    pub tier: GrokTier,
    /// Unix timestamp reported by `/v1/models`; the catalogue is static, so a
    /// fixed date is honest — it is when these ids were introduced here.
    pub created: u64,
}

/// Chat products, in the order `/v1/models` lists them.
///
/// Images and video are deliberately absent: they have their own endpoints and
/// quota windows on grok.com, and pretending they are chat models would put a
/// half-working product behind a chat interface.
pub const CHAT_MODELS: &[GrokModel] = &[
    GrokModel {
        id: "grok-chat-fast",
        upstream_model: "grok-chat-fast",
        mode: "fast",
        tier: GrokTier::Basic,
        created: 1_765_000_000,
    },
    GrokModel {
        id: "grok-chat-auto",
        upstream_model: "grok-chat-auto",
        mode: "auto",
        tier: GrokTier::Super,
        created: 1_765_000_000,
    },
    GrokModel {
        id: "grok-chat-expert",
        upstream_model: "grok-chat-expert",
        mode: "expert",
        tier: GrokTier::Super,
        created: 1_765_000_000,
    },
    GrokModel {
        id: "grok-chat-heavy",
        upstream_model: "grok-chat-heavy",
        mode: "heavy",
        tier: GrokTier::Heavy,
        created: 1_765_000_000,
    },
];

/// Every model id this leaf serves, for `/v1/models`.
pub fn all_ids() -> impl Iterator<Item = &'static str> {
    CHAT_MODELS.iter().map(|m| m.id)
}

/// Resolves a client model id to its catalogue row.
///
/// Exact match only. A prefix match would look friendlier and then quietly send
/// `grok-4-heavy-turbo` to the wrong product, which on this API means answering
/// with a different model than the client asked for.
#[must_use]
pub fn resolve(model: &str) -> Option<&'static GrokModel> {
    CHAT_MODELS.iter().find(|m| m.id == model)
}

/// Whether the name is *meant* for this leaf, whether or not it resolves.
///
/// Used to distinguish "grok model, but this one does not exist" (404 with the
/// list) from "not a grok model at all" (the Claude path owns it).
#[must_use]
pub fn is_grok_name(model: &str) -> bool {
    model.starts_with("grok")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_catalogue_id_resolves_to_itself() {
        for row in CHAT_MODELS {
            let found = resolve(row.id).expect("catalogue row must resolve");
            assert_eq!(found.id, row.id);
            assert_eq!(found.mode, row.mode);
        }
    }

    #[test]
    fn ids_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for id in all_ids() {
            assert!(seen.insert(id), "duplicate model id {id}");
        }
    }

    #[test]
    fn unknown_grok_names_are_recognised_but_not_resolved() {
        assert!(is_grok_name("grok-chat-heavy"));
        assert!(is_grok_name("grok-4-nope"));
        assert!(resolve("grok-4-nope").is_none());
        assert!(!is_grok_name("claude-sonnet-5-5-20260514"));
    }

    #[test]
    fn tier_order_matches_subscription_rank() {
        assert!(GrokTier::Heavy > GrokTier::Super);
        assert!(GrokTier::Super > GrokTier::Basic);
    }
}
