# Gemini and ChatGPT leaves: reuse, not rewrite

Measured 2026-12-16: with fresh cookies the leaf passes authentication and the site
answers `1060 "Gemini isn't available in your region yet"` for this host's network
(exit 65.109.212.154, Hetzner FI). The site's own UI in the fleet browser lands on the
marketing page instead of `/app` from that same address, so the refusal is the egress,
not the cookie — and the leaf now says exactly that (`region_blocked`, 503) instead of
"is signed out". `clover-live/refresh-gemini.py` pushes the browser's current cookies
into the engine, because `__Secure-1PSIDTS` rotates on its own and a stale one answers
401 within minutes.

Status: both leaves written and wired. Gemini is held back only by egress (see the
Gemini section); ChatGPT serves live turns, streaming and tool calls on a free
account. Claude account remains blocked on Anthropic's
verification portal; neither leaf depends on it.

## The ChatGPT gate, measured (2026-12-15)

The site demands three things of a turn: a requirements token (`p`), a
proof-of-work answer, and — for some accounts — a Turnstile token. Ported from
`xtekky/gpt4free` (MIT, active) and replayed against our own account with plain
Python: `GET /api/auth/session` → build `p` → `POST
/backend-api/sentinel/chat-requirements` → solve the proof → `POST
/backend-api/f/conversation` answered **200 with a real reply**. Turnstile came
back `required: true` in the handshake and was then not enforced on the turn, so
this account needs **no browser at all**.

That is the whole reason this leaf is a port and not a browser: the reference
implements Turnstile as a linear bytecode interpreter over the `dx` challenge
(`process_turnstile`), which ports to Rust, and the account we hold does not even
reach it.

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
3. **Shared tool bridge** — done. `providers/shared/toolbridge.rs`, moved out of the
   Grok leaf with a re-export so nothing else had to move. Gemini uses it today;
   ChatGPT will. Message flattening (`render_messages`) moved with it.
4. **Per-account fingerprint** — done for the engine's own clients
   (`utils::profile_for_account`). The Gemini leaf cannot honour it: its client is
   the crate's `reqwest`, recorded in the ADR as the price of the dependency.
5. **Sticky egress** — done for Grok and Gemini (`egress` on the account, its own
   client per egress). Claude accounts are bare session keys in `cookie_array` and
   have nowhere to hang a proxy yet.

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
