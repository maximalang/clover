# Gemini and ChatGPT leaves: reuse, not rewrite

Status: planned. Claude account remains blocked on Anthropic's verification portal;
these two leaves do not depend on it.

## Why this is now a small job

Two MIT-licensed Rust projects already speak these protocols. Neither is a fork
obligation (MIT is compatible with this AGPL engine), and both are Rust, so they
drop in as modules instead of becoming another Python sidecar — which the project
rules forbid.

| Site | Reference | What it gives us | Licence |
| --- | --- | --- | --- |
| gemini.google.com | `11philip22/gemini-chat-api-rs` (crate `gemini-chat-api`) | Cookie auth (`__Secure-1PSID` + `__Secure-1PSIDTS`), `SNlM0e`/`bl`/`f.sid` scraping, `StreamGenerate` request shape, `)]}'` chunk parsing, conversation continuation, image upload | MIT |
| chatgpt.com | `utksh1/conduit` | Sentinel handshake (`prepare`/`finalize`), proof-of-work in both the current prekey scheme and the legacy SHA3-512 scheme, session warmup, chunked-cookie handling, cf cookie preservation, SSE relay | MIT |

Both must be read before trusting: they are small, single-author projects, and the
sites they target change without notice. The rule is the same as for Grok — port
the *behaviour* into our leaf, keep our own account store, our own fingerprint
policy and our own tests; never call their binaries.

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
