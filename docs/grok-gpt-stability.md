# Grok and ChatGPT: what was measured on 2026-12-16

Both leaves were driven live through `127.0.0.1:8484` on the `clover-live` build.
Nothing here is guessed: every number is a response from the site.

## Grok: the tool brief was the outage

`grok-chat-fast` asked to "call a tool" through the first-person XML bridge took
**189 seconds** to answer with the call (or ran into the 300-second deadline and
looked like a hang). The same request phrased as *"write the request for an
external executor"* (`ToolConfig::inject_requests`) came back correctly in
**5.7 seconds** — same JSON on the wire, same parser, only the speaker differs.

- `grok::chat::build_prompt` now uses the generator brief.
- The streaming sieve holds a reply that opens with `{` until it parses into
  calls, so a generator answer no longer leaks to the client as prose and then
  has nothing left to parse.
- Live after the change: a tool call arrives in 6.8 s (non-stream) and as a
  proper `delta.tool_calls` frame with `finish_reason: tool_calls` (stream).
- Asking for plain text with tools declared still answers plain text (7.3 s).

## Grok: pool fallback

`handle` walks the account pool when a failure belongs to the account
(`Auth`, `Quota`, `RateLimit`, `AntiBot`, `Timeout`, `Transport`, 5xx). A bad
request and site-wide congestion stop the walk — they would be the same on
every account.

## ChatGPT: what was made steady

- **One turn at a time per account** (`GATES` in `chatgpt::chat`): two turns in
  flight on one cookie is the traffic shape a bot check looks for, and it raced
  the token handshake with itself. A request for a busy account waits.
- **Token refusal is retried once** with a freshly minted token
  (`ChatgptError::SessionRefused` → `forget_token` → one more handshake). Only
  a second refusal is reported as a dead cookie.
- **Pool fallback**: a dead cookie, rate limit, challenge or protocol surprise
  moves the request to the next eligible account; `BadRequest` does not.
- **Paid models skip free accounts** instead of being asked and refused.

## Forced `tool_choice` (`required` / named)

The plain generator brief is ignored for a forced choice: on `gpt-5-auto` a
greeting answered in prose **4 times out of 4**, even with a reminder in the
last line. A strict brief — *"The client requires a tool call this turn. A
worded answer is not allowed, even for a greeting…"* followed by the functions
and the exact answer format — produced the JSON call **6 times out of 6** and
still picked the right function for a weather or a door question.

- `inject_requests` uses the strict brief whenever `tool_choice` forces a call.
- A missed forced call is retried twice with `insist` (the demand repeated in
  the last line); after that the answer is returned as it is — no call is
  invented.
- Still not deterministic: in a later 3-trial batch `required` was 2/3 and
  `named` 0/3, and in a 2-trial batch right after `named` was 2/2. The retry
  costs about 4–5 s per attempt and is visible in latency (13–16 s for a miss).

## A parsing bug found while measuring

`ToolConfig::parse` ran even when no tools were declared, and its JSON-envelope
branch trimmed the answer at the first `{` whether or not a call came out of it.
A request without `tools` that legitimately answered with JSON got an empty
`content` back (seen live: a JSON object returned as `completion_tokens: 0`).

- `parse_with` now returns the text untouched when the declared set is empty.
- The envelope branch trims the text only when it actually produced calls.
- Live after the fix: a requested JSON object comes back verbatim.

## Limits met on the site (not defects)

- Grok free accounts: after the probing session both answered `no quota left on
  the site` → `429`, breaker cooldown **21600 s** (6 h).
- ChatGPT free account: after ~30 turns the site answered `429 chatgpt.com asked
  to retry later` (`upstream_rate_limited`). It is a message-rate limit, not a
  ban; the leaf reports it as 429.

## The plus account and the plan field

A paid account signed in through BrowserOS was read as **free**: `probe()` looked at
`user.plan_type`, while the session answer now carries the plan as
`account.planType` (`"plus"`). `plan_is_paid()` accepts `account.planType`,
`account.plan_type`, `user.plan_type` and `user.planType`.

- Account `gpt-plus` registered through `POST /api/accounts` → status `advanced`,
  and `/v1/models` started listing the paid models.
- Live: `gpt-6` answered in 5.5 s, `gpt-5.6-terra` in 10.8 s.
- `gpt-6` with tools and `tool_choice: auto` picks the right function:
  door question → `get_secret_code {"door_id":42}`, weather → `get_weather
  {"city":"Пермь"}`.
- `gpt-6` ignores a forced `tool_choice` completely (0/3 `required`, 0/3 named, even
  with the strict brief and both insist retries). Asked as plain text it answers
  `{"error":"Функция get_secret_code недоступна."}` — the model knows it has no
  tools on the site and will not pretend. This is a limit of the prompt bridge on
  that model, not of the leaf; `gpt-5-auto` does follow the strict brief some of
  the time.

## `Retry-After`

The turn response's `Retry-After` header is now read and passed on with
`RateLimit` / `Congestion`, so a client backs off for the interval the site named
instead of retrying straight away.

## Tests

`cargo test --release --lib` — 306 passed. `cargo clippy --release --lib` — 0
warnings.
