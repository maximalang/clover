# Gemini and ChatGPT leaves: reuse, not rewrite

Status: planned. Claude account remains blocked on Anthropic's verification portal;
these two leaves do not depend on it.

## How the upstream code is taken

Decided in [adr-0001-leaf-dependencies.md](adr-0001-leaf-dependencies.md): Gemini
as a pinned crates.io dependency behind our adapter, ChatGPT as a pinned vendored
snapshot of `conduit`'s `auth/` and `chatgpt/` modules, refreshed only by
`scripts/sync-vendor.sh`. Nothing is copied into `src/`.

## What the engine needs first

1. **Leaf registry** — done. `src/providers/mod.rs::LEAVES` plus `leaf_for(model)`;
   the dispatcher asks the table instead of hard-coding a provider.
2. **Account store** — done for claude and grok (`/api/accounts`). Both new leaves
   plug into the same endpoints with their own `provider` string.
3. **Shared tool bridge** — not done. `src/providers/grok/tools.rs` (1,228 lines)
   is the whole prompt-based tool protocol: instruction preamble, stream sieve,
   JSON extraction, `tool_calls` reconstruction, continuation after `role: tool`.
   Gemini and ChatGPT have no native function calling on the web endpoints, so they
   need exactly this. Extract it as `providers/shared/toolbridge.rs` before writing
   either leaf, or the same parser gets written three times.
4. **Per-account fingerprint** — done for both leaves now (`utils::profile_for_account`).
   Both new leaves must use it from the first commit.
5. **Sticky egress** — not done. One proxy per account, not one for the engine.

## Acceptance per leaf

- `/v1/chat/completions` answers plain and streamed, `[DONE]` included.
- `tools` + `tool_choice: required` produces a real `tool_calls`, and a following
  `role: tool` message continues the same conversation.
- `/healthz` reports the leaf ready only when it has at least one usable account.
- A 429/403 from the site parks that account and does not fail the request if
  another account can serve it.
- Secrets never reach the log; a test proves it, as `ab5f2e7` did for Claude.
- Fixtures recorded from a live session replay in tests; no network in CI.

## Known risks, in order

1. **Proof-of-work drift (ChatGPT).** The scheme changed once already; the solver
   needs both modes and a live check that fails loudly rather than silently
   returning garbage tokens.
2. **Arkose on some accounts (ChatGPT).** Needs a captcha hook; the fleet already
   has one (`sursolver-captcha`).
3. **Token rotation (Gemini).** `__Secure-1PSIDTS` is refreshed by the site; an
   account that loses it silently starts returning empty answers.
4. **`bl` version drift (Gemini).** Scraped from the page each run; a hard-coded
   value goes stale within weeks.
