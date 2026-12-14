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

### gemini.google.com — crates.io dependency

`gemini-chat-api` 0.1.6, MIT, 687 lines, `has_lib`, published 2026-07. It exposes
`AsyncChatbot::new(psid, psidts, model, proxy, timeout)` and
`ask(prompt, image) -> ChatResponse`, which is exactly the shape a leaf needs; it
keeps conversation ids itself. Its dependency tree is small: `reqwest` + `tokio`.

The cost is honest and must be written down: it brings a **second HTTP stack**
(`reqwest`, its own TLS) next to our `wreq`, so a Gemini account does not get the
per-account fingerprint or the engine's sticky egress. For Gemini that is
acceptable — its gate is session/cookie-based, not TLS — but it is the thing that
will bite first if it ever bites.

Tripwire: if Gemini starts answering 403/429 to a session that works in a browser,
the adapter's internals get ported onto `wreq` like Grok's. The adapter boundary
exists so that this is a one-file change.

### chatgpt.com — pinned vendored snapshot

`conduit` is MIT and already built on **`wreq` 6.0.0-rc.29 + `wreq-util`
3.0.0-rc.14**, the same HTTP stack as this engine — its request code compiles
against ours almost as-is. But it is an application: depending on it as a git
dependency would pull `axum`, `rusqlite` (bundled SQLite), `bcrypt`,
`jsonwebtoken`, `dotenv`, `tracing-subscriber`, and a database layer we have no
use for. That is the "лишнее" to refuse.

So: vendor `src/auth/` (cookie handling, token manager) and `src/chatgpt/`
(sentinel handshake and proof-of-work) from a pinned commit, drop their
application-level modules, and keep the rest ours. MIT notice and upstream commit
travel with the files.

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

## Rejected

- **Fork clewdr-style for each site.** Four forks, four upgrade paths, four sets
  of secrets handling.
- **Depend on `conduit` as a library.** An entire web application as a dependency
  for two files.
- **Reimplement from scratch.** The protocols drift monthly; a hand-written client
  is a permanent maintenance cost paid by whoever is on duty when it breaks.
