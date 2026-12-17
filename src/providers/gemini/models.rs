//! Which Gemini models this leaf serves.
//!
//! The site picks a model by a *ticket* sent in a header plus a numeric mode in the
//! payload; there is no name in the request at all. So an id here is our own name
//! for a pair of numbers that the site understands today. When Google reshuffles
//! them, this file is the only thing that changes.
//!
//! `advanced` marks the models that need a paid Google plan, so a free account is
//! told why instead of getting an opaque upstream failure.

/// One model this leaf can route to.
#[derive(Debug, Clone, Copy)]
pub struct GeminiModel {
    /// The id a client asks for, and what `/v1/models` advertises.
    pub id: &'static str,
    /// The site's numeric mode, sent at payload slot 79.
    pub mode: i64,
    /// Reasoning depth, sent at payload slot 17.
    pub think: i64,
    /// The site's routing ticket, sent as `x-goog-ext-525001261-jspb`.
    /// `None` means "whatever the account has by default".
    pub ticket: Option<&'static str>,
    /// Needs a paid Google plan.
    pub advanced: bool,
}

/// Every served model.
pub static MODELS: &[GeminiModel] = &[
    GeminiModel {
        id: "gemini-4-hydrogen",
        mode: 1,
        think: 4,
        ticket: Some("56fdd199312815e2"),
        advanced: false,
    },
    GeminiModel {
        id: "gemini-3.8-flash",
        mode: 1,
        think: 4,
        ticket: None,
        advanced: false,
    },
    GeminiModel {
        id: "gemini-3.7-flash",
        mode: 1,
        think: 4,
        ticket: None,
        advanced: false,
    },
    GeminiModel {
        id: "gemini-3.6-flash",
        mode: 1,
        think: 4,
        ticket: None,
        advanced: false,
    },
    GeminiModel {
        id: "gemini-4-neon",
        mode: 3,
        think: 4,
        ticket: Some("e6fa609c3fa255c0"),
        advanced: true,
    },
    GeminiModel {
        id: "gemini-4-argon",
        mode: 8,
        think: 4,
        ticket: Some("95a4c0abcba24364"),
        advanced: true,
    },
    GeminiModel {
        id: "gemini-4-carbon",
        mode: 8,
        think: 4,
        ticket: Some("f44d2958d1f0189a"),
        advanced: true,
    },
];

/// The model used when a client asks for something this leaf does not know but
/// that is clearly meant for Gemini.
pub static DEFAULT_MODEL: &str = "gemini-3.6-flash";

/// Does this leaf serve `model`?
#[must_use]
pub fn is_gemini_name(model: &str) -> bool {
    model.trim().to_ascii_lowercase().starts_with("gemini-")
}

/// The served model with this id, or the default for an unknown Gemini name.
#[must_use]
pub fn resolve(model: &str) -> Option<&'static GeminiModel> {
    let wanted = model.trim().to_ascii_lowercase();
    MODELS
        .iter()
        .find(|candidate| candidate.id == wanted)
        .or_else(|| {
            MODELS
                .iter()
                .find(|candidate| candidate.id == DEFAULT_MODEL)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_advertised_id_resolves_to_itself() {
        for model in MODELS {
            let resolved =
                resolve(model.id).unwrap_or_else(|| panic!("{} does not resolve", model.id));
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
        assert!(is_gemini_name("gemini-3.6-flash"));
        assert!(is_gemini_name("GEMINI-4-ARGON"));
        assert!(!is_gemini_name("grok-chat-fast"));
        assert!(!is_gemini_name(""));
    }

    #[test]
    fn an_unknown_gemini_name_falls_back_to_the_default_instead_of_failing() {
        // The site ships new names between our releases; refusing the request would
        // break a client that is simply newer than this list.
        let model = resolve("gemini-9.9-imaginary").expect("falls back");
        assert_eq!(model.id, DEFAULT_MODEL);
    }

    #[test]
    fn the_default_is_advertised_and_free() {
        let model = resolve(DEFAULT_MODEL).expect("present");
        assert!(!model.advanced, "the default must work on a free account");
    }
}
