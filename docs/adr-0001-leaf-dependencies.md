# ADR 0001: how third-party protocol code enters the engine

Status: accepted. Applies to the Gemini and ChatGPT leaves.

## The question

Every leaf speaks a protocol nobody documents, and projects that already speak
it exist. Do we depend on them, vendor them, or port them?

## The rule

Upstream code enters the repository in exactly two ways, and never a third:

1. **A crates.io dependency** — when the project is a library, small, and its
   dependency tree is already close to ours. Pinned to an exact version, wrapped
   immediately in an adapter module of ours, so the rest of the engine never sees
   its types. Update: `cargo update -p <crate> --precise <version>`.
2. **A pinned vendored snapshot** — when the project is an application (it drags
   its own HTTP server, database, auth stack) but two or three of its files are
   worth having. Files live under `vendor/<project>/`, carry their MIT notice and
   the upstream commit in `vendor/<project>/SOURCE`, and are refreshed only by
   `scripts/sync-vendor.sh`. Update: run the script, read the diff, commit.

What is banned: copying upstream source into `src/` and editing it in place. That
is how a fork becomes un-updatable — the copy drifts, the upstream fix cannot be
applied, and nobody remembers which lines are ours.

## Decisions

### gemini.google.com — our own wire, ported from maintained clients

**This ADR first chose `gemini-chat-api` 0.1.6, and that choice was measured and
reversed.** The crate still speaks the site's language of June 2024: a hardcoded
`bl=boq_assistant-bard-web-server_20240625.13_p0`, no `SAPISIDHASH` signature, no
model ticket. Replayed against the live site on 2026-12-15 that exact request
answers `400` (`,["er",null,null,null,null,400,…]`), so the dependency produced a
leaf that could never answer — not a leaf that answered worse. The dependency is
gone; keeping it would be keeping a corpse.

What stands in its place is one file, taken from the live contract of maintained
web clients rather than guessed: `bl` scraped from the page, requests signed with
`SAPISIDHASH` from the `SAPISID` cookie, `X-Goog-AuthUser` for accounts with
several Google logins, the model as a ticket header plus a numeric mode in payload
slot 79, and answers read out of the length-prefixed frames. The cost the ADR
predicted for the dependency — a second TLS stack and no fingerprint of ours — is
paid off: the leaf uses the same `wreq` client as the others.

Tripwire unchanged: if Gemini starts refusing a session that works in a browser,
the check is the egress first, the wire second.

### chatgpt.com — ported from a maintained open implementation, kept ours

**Rewritten 2026-12-15 on the owner's decision.** The earlier plan was a pinned
vendored snapshot of `conduit`'s `auth/` and `chatgpt/`. Measured and rejected:

- `utksh1/conduit` has **no licence file at all**, so its code cannot legally be
  copied into this repository; the ADR's "conduit is MIT" was never true.
- Its last push is 2026-09-10, and `src/chatgpt/sentinel.rs` speaks only
  proof-of-work against `/backend-api/sentinel/chat-requirements`. The live site
  now runs `chat-requirements/prepare` → `conversation/init` →
  `chat-requirements/finalize`, demands a **Turnstile** token and a
  `castle_request_token`, and posts the turn to `/backend-api/f/conversation`.
  Vendoring it would have bought a protocol from before the gate we cannot pass.

So the rule for this leaf is the owner's: take the protocol from a **maintained
open implementation in another language** as a reference, port the logic into our
Rust, and keep the code ours. Provenance is recorded in the leaf module header
(repository, commit, date, and what was taken), because a port without provenance
is indistinguishable from a guess six months later.

The engine has no native function calling on this endpoint either, so the leaf uses
`providers::shared::toolbridge` — but with its **request-generator** brief, not the
first-person one. Measured live on 2026-12-15: this model answers "that function is
unavailable in this chat" to the first-person block however it is phrased — plain,
insistent, and with a few-shot example — while it will happily write the request for
somebody else to run. The site wraps that literal JSON in `<escape>…</escape>`, which
the parser strips; calls come back as ordinary OpenAI `tool_calls` with
`finish_reason: "tool_calls"`.

Turnstile is the one thing no port can compute: it runs the site's challenge in a JS
engine. It is asked for in the handshake and not enforced on the turn for our account,
so the leaf sends the turn without it and logs when the site starts asking for real;
the concept's risk list already assigns a solver to the fleet's captcha hook
(`sursolver-captcha`) rather than to a browser inside the binary.

## Layout

```
vendor/
  NOTICE.md                 licences of everything vendored, and why
  conduit/SOURCE            owner/repo, commit sha, date, file list
  conduit/auth/...
  conduit/chatgpt/...
docs/adr-0001-leaf-dependencies.md
scripts/sync-vendor.sh      the only way vendored files change
```

A vendored tree must contain a `SOURCE` file; `scripts/sync-vendor.sh` refuses to
update a directory without one, so nothing arrives un-pinned.

## What both leaves still need from us

Vendoring settles the protocol, not the leaf. Before either site answers a chat
request it needs:

- an entry in `providers::LEAVES` and a module implementing the leaf;
- the shared tool bridge (currently 1,228 lines inside `providers/grok/tools.rs`)
  extracted, because neither web endpoint has native function calling;
- per-account egress, since neither upstream gives us one;
- account CRUD through `/api/accounts` with its own `provider` string;
- fixtures recorded live and replayed in tests, as Grok does.

## What the Gemini leaf actually cost, measured

`gemini-chat-api 0.1.6` landed as a dependency and the leaf is written against it.
The prediction in the cost table held, and two things were not predicted:

- The second TLS stack is real: `reqwest` + `rustls` + `webpki-roots` now sit in the
  tree next to `wreq`. It compiles and links, but a Gemini account has no
  fingerprint of ours — it is a stock `reqwest` client with `Cookie` header values.
- The crate returns a finished answer, so the leaf cannot stream. A streaming client
  gets the whole answer in one SSE frame and `[DONE]`. That is a visible difference
  from Grok, recorded here rather than papered over.

What the shared bridge saved: the leaf needed no tool parsing of its own — tools are
described into the prompt and calls are read back by `providers::shared::toolbridge`,
which moved out of the Grok leaf for exactly this.

## Rejected

- **Fork clewdr-style for each site.** Four forks, four upgrade paths, four sets
  of secrets handling.
- **Depend on `conduit` as a library.** An entire web application as a dependency
  for two files.
- **Reimplement from scratch.** The protocols drift monthly; a hand-written client
  is a permanent maintenance cost paid by whoever is on duty when it breaks.
